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
	"context"
	cryptorand "crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"math/rand/v2"
	"mime"
	"net"
	"net/http"
	"net/url"
	"reflect"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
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

// decisionsPath is the decisions surface route (ODD local-inference-decisions
// T2, S4): the provider's native text-decisions endpoint. It is served like
// every other route — byte for byte, the caller's method as-is (the route
// allowlist carries no method policy, and POST-only is the upstream's own
// contract to answer) — and its usage shape is read by a decisions-surface
// capture alone (telemetry.NewDecisionsCapture), so no other surface's
// accounting ever sees the decisions keys.
const decisionsPath = "/v1/decisions"

// Paths are the OpenAI-compatible routes this relay serves. Anything else is a
// 404: it proxies a known surface, not an arbitrary tunnel.
//
// /v1/usage is proxied even though it is not a generation surface: the API
// meters it with its own per-key budget (30 rpm upstream), so callers query it
// through the same gate instead of bypassing it. /v1/responses is the
// reasoning-effort surface; it is passed through byte for byte like every
// other route.
//
// /v1/rerank and /v2/rerank are the rerank surface: the official API serves
// the same endpoint on both, /v2/rerank as an alias of /v1/rerank. The relay
// accepts both paths; see upstreamPath for how /v2/rerank reaches the
// upstream.
//
// /v1/decisions is the decisions surface (ODD local-inference-decisions T2,
// S4): the official API answers POST /v1/decisions with typed questions over
// text and a usage object naming its counts input_tokens and output_tokens
// (output 0 by contract). The relay forwards it byte for byte like every
// other route — the caller selects the model, never the relay (ADR 0003) —
// and the telemetry capture reads the decisions usage shape
// (internal/telemetry).
//
// GET /v1/models/{id} is deliberately NOT served: the provider's API does not
// expose single-model retrieval, so proxying it would tunnel a route that
// always answers 404 upstream.
var Paths = append([]string{"/v1/models", "/v1/chat/completions", "/v1/embeddings", "/v1/responses", "/v1/usage", "/v1/rerank", "/v2/rerank", decisionsPath}, imagePaths...)

// RoutePrefixes returns the distinct mux dispatch patterns the served paths
// live under ("/v1/", "/v2/" today), in the order Paths first names them.
// It is derived from Paths and nothing else, so the declaration above stays
// the single source of truth for routing: a path added to Paths brings its
// prefix with it, and no second route list can drift out of sync. The patterns
// are subtree patterns, so anything under a declared prefix still reaches the
// relay and gets its own OpenAI-shaped refusal rather than a router 404.
func RoutePrefixes() []string {
	seen := map[string]bool{}
	prefixes := []string{}
	for _, path := range Paths {
		rest := strings.TrimPrefix(path, "/")
		slash := strings.IndexByte(rest, '/')
		if slash < 0 {
			continue // a path with no route segment names no subtree to dispatch
		}
		prefix := "/" + rest[:slash+1]
		if !seen[prefix] {
			seen[prefix] = true
			prefixes = append(prefixes, prefix)
		}
	}
	return prefixes
}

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
	// Nil (the default) records nothing and changes no behaviour: New reads it
	// as no log — isNilUsage catches an unset interface and a typed nil alike —
	// and the relay drives noopUsageLog in its place, so no capture is enabled
	// and no counter moves. A construction site never repeats a nil guard and a
	// caller that forgets one can neither enable capture nor panic; assign the
	// interface only from a log that is actually open.
	Usage UsageLog
	// Budget is required: it is the only thing standing between a caller and an
	// image bill nobody has measured. A relay built without one would have to
	// forward image routes blind, so it is not built at all.
	Budget *budget.Guard
	// Retry bounds the retry path for forwarded requests. MaxRetries is the
	// number of additional attempts after the first; 0 disables the retry path
	// entirely. The command's stated default is 0 (NAN_PROXY_RETRIES): an
	// unconfigured relay makes a single attempt, and enabling retries is an
	// explicit operational decision (audit-consolidation-4 D2); the relay's own
	// zero value stays "disabled" for that explicit one-attempt configuration.
	Retry Retry
	// ResponseHeaderTimeout bounds the time from sending a request to receiving
	// the response headers, so a hung upstream cannot hold a slot until the
	// slot TTL fires. It applies to the relay's own default transport only; a
	// caller-supplied Transport owns its own timeout. Zero (the default) takes
	// DefaultResponseHeaderTimeout: a header-less upstream is bounded and the
	// slot returns. The bound covers the headers only — a streaming answer
	// that starts headers promptly is never cut off by it.
	ResponseHeaderTimeout time.Duration
	// RequestTimeout is the overall deadline for one forwarded request, applied
	// per request through its context. Zero (the default) means no deadline,
	// which is today's behaviour: streaming answers are not held back by a
	// client-side timeout.
	RequestTimeout time.Duration
	// StreamIdleTimeout bounds how long a negotiated SSE stream may produce no
	// byte before the relay aborts it: a derived per-request context is
	// cancelled, the blocked read fails, and the abort is classified exactly
	// like a truncated stream. Zero (the relay's own default) disables the
	// bound; the command's stated default is 300s
	// (NAN_PROXY_STREAM_IDLE_TIMEOUT), so an unconfigured relay bounds idle
	// streams by default and an explicit 0 stays an explicit opt-out. The
	// bound covers the streamed body of the negotiated SSE answer only — the
	// upstream call, every non-streaming body and the caller's own cancellation
	// are untouched by it.
	StreamIdleTimeout time.Duration
	// Warn receives one correlated line per failure the relay makes visible:
	// a relay-authored upstream failure, a stream interrupted after headers
	// were sent, a client departure before the terminal completion signal, and
	// a telemetry failure — a usage record the log could not append or a
	// rotation the logger could not complete (T3).
	// The lines are the structured key=value shape providers/nan/README.md
	// documents. Nil (the default) logs through the standard logger. A line
	// never carries headers, credentials or bodies.
	Warn func(format string, args ...any)
}

// UsageLog is the surface the relay drives on the usage log: append one
// record, and report how many rotations the logger could not complete.
// *telemetry.Logger is the production implementation; the interface exists so
// a failing writer can be pinned in tests, and so every write failure and
// rotation failure is observable instead of swallowed (ODD
// nan-failure-observability T3).
type UsageLog interface {
	Write(record telemetry.Record) error
	RotationFailures() int64
}

// noopUsageLog is the UsageLog the relay drives whenever Config.Usage names
// no log: every write is discarded, no rotation failure is ever observed, and
// no record is ever built for a caller to count. New reads an unset (or
// typed-nil) Usage as no log, so every write site drives this stand-in instead
// of a nil or typed-nil writer: a construction site never repeats a nil guard,
// and a caller that forgets one can neither enable capture nor panic (advisory
// R2-usage-interface-typed-nil).
type noopUsageLog struct{}

func (noopUsageLog) Write(telemetry.Record) error { return nil }

func (noopUsageLog) RotationFailures() int64 { return 0 }

// isNilUsage reports whether usage names no log: an unset interface, or a
// typed nil — a nil *telemetry.Logger assigned to the interface reads as "set"
// to a plain nil check, which is the maintenance trap New reads away.
func isNilUsage(usage UsageLog) bool {
	if usage == nil {
		return true
	}
	value := reflect.ValueOf(usage)
	return value.Kind() == reflect.Pointer && value.IsNil()
}

// Retry is the bounded retry policy for one forwarded request. One retry
// budget applies per client request, never per hop: the budget guard is
// debited once in ServeHTTP and a retry never re-admits it.
type Retry struct {
	// MaxRetries is the number of additional attempts after the first. 0
	// disables the retry path entirely; the command's stated default is 0.
	MaxRetries int
	// RetryAfterCap bounds how long an upstream Retry-After may delay a retry.
	// Zero picks defaultRetryAfterCap.
	RetryAfterCap time.Duration
}

const (
	// retryBackoffBase and retryBackoffMax bound the capped exponential
	// backoff used when the upstream did not state a Retry-After.
	retryBackoffBase     = 250 * time.Millisecond
	retryBackoffMax      = 2 * time.Second
	defaultRetryAfterCap = 30 * time.Second
	// maxRetryBodyBytes bounds how much of a request body the relay holds in
	// memory so a retry can re-wrap it. A body beyond this is forwarded
	// byte for byte but never retried: a consumed body is never resent from a
	// saved prefix alone.
	maxRetryBodyBytes = 1 << 20
	// maxDrainBytes bounds how much of a response body is drained before
	// closing it after an early client exit, so the connection can return to
	// the keep-alive pool without holding a megabyte.
	maxDrainBytes = 8 << 10
	// DefaultResponseHeaderTimeout is the stated default for the upstream
	// response-header wait: how long the relay waits for the response headers
	// before aborting the attempt, so an upstream that accepts and never
	// answers releases its slot within a bounded wait instead of holding it
	// forever (S7/F2). A behaviour default, not a measured limit: it covers
	// slow legitimate first bytes, and NAN_PROXY_RESPONSE_HEADER_TIMEOUT
	// overrides it. The bound covers the headers only — a streaming answer
	// that starts headers promptly runs to its end however long it takes.
	DefaultResponseHeaderTimeout = 60 * time.Second
	// DefaultStreamIdleTimeout is the stated default for the streamed-answer
	// idle bound: how long a negotiated SSE stream may produce no byte before
	// the relay aborts it, so a stalled upstream releases its slot within a
	// bounded wait instead of holding it until the slot TTL fires. A behaviour
	// default, not a measured limit: NAN_PROXY_STREAM_IDLE_TIMEOUT overrides
	// it and 0 (or the off family) disables the bound.
	DefaultStreamIdleTimeout = 300 * time.Second
	// modelPeekBytes bounds the request-body prefix read to learn which model
	// a request names for per-model slot selection: the same bounded peek the
	// telemetry capture uses, never a second full body read.
	modelPeekBytes = 16 * 1024
)

const (
	// DefaultQueueWaitMs is how long a request may wait in the bounded admission
	// queue — for a concurrency slot or a rate admission — when the limits state no
	// queueWaitMs: the slot-queue feature's stated default, a behaviour choice
	// rather than a measured limit. A stated 0 keeps instant refusal.
	DefaultQueueWaitMs = 30000
	// DefaultMaxQueued is how many requests may wait in that queue at once when
	// the limits state no maxQueued. A stated 0 means no queueing.
	DefaultMaxQueued = 32
)

// queueWaitMsInForce is the queue wait in force: the stated value when the
// limits state one, the stated default when they do not.
func queueWaitMsInForce(value *int) int {
	if value == nil {
		return DefaultQueueWaitMs
	}
	return *value
}

// maxQueuedInForce is the queue cap in force: the stated value when the limits
// state one, the stated default when they do not.
func maxQueuedInForce(value *int) int {
	if value == nil {
		return DefaultMaxQueued
	}
	return *value
}

// Metrics are the counters a /metrics endpoint exposes.
type Metrics struct {
	Requests       atomic.Int64
	RejectedBusy   atomic.Int64
	RejectedRate   atomic.Int64
	RejectedBudget atomic.Int64
	// Queued counts requests that had to wait in the bounded admission queue at
	// least once — for a concurrency slot or a rate admission — whether they were
	// later admitted, timed out or left. It never overlaps RejectedBusy or
	// RejectedRate: a wait that ends in admission is not a refusal, and a
	// refusal that never waited moves only the matching rejection counter.
	Queued atomic.Int64
	// UpstreamTransportFailures counts forwarded attempts that never got an
	// upstream response: the client's Do failed at the transport level
	// (connection refused, DNS failure, timeout). An answered status is not
	// a transport failure, whatever the status was.
	UpstreamTransportFailures atomic.Int64
	// UpstreamErrorResponses counts forwarded attempts whose response was
	// retryable or failed: 429 and the 5xx range. It counts responses, not
	// client requests, so a retried attempt that also answered 5xx adds one
	// more. Terminal-by-design statuses (402, 404, and every other non-
	// retryable 4xx) never count: the provider gave a final answer.
	UpstreamErrorResponses atomic.Int64
	// UpstreamRetries counts retry decisions fired on forwarded requests: each
	// retryable upstream failure (429, or a 5xx other than 501/505) that
	// triggered another attempt. It counts decisions, not client requests, so a
	// request that retries twice moves it twice.
	UpstreamRetries atomic.Int64
	// RetryExhausted counts requests answered with the relay's own classified
	// upstream-failure error because the retry budget was spent, or because the
	// retry could not be re-acquired under the gates. It never overlaps
	// UpstreamErrorResponses, which counts the retryable responses themselves.
	RetryExhausted    atomic.Int64
	StreamInterrupted atomic.Int64
	// StreamClientLeft counts responses whose stream ended because the
	// caller left before the body did AND before the stream delivered its
	// terminal completion signal to the caller — written successfully, never
	// merely seen on the read side: a failed write to the caller, or an
	// upstream read that failed after the caller's request context was
	// already cancelled. A client that closes after the delivered terminal
	// signal is a clean end, not a departure, and moves no counter. It never
	// overlaps StreamInterrupted — a departure is not upstream distress — so
	// a dashboard watching for interrupted streams stays clean when clients
	// come and go.
	StreamClientLeft atomic.Int64
	// ResponseInvalidUTF8 counts forwarded responses whose body carried
	// invalid UTF-8: one per response, however many invalid sequences the
	// body held. A valid body — including a multi-byte character split across
	// reads — never moves it. The bytes on the wire are never rewritten: the
	// counter, the record mark and the warn line only make the fact visible.
	ResponseInvalidUTF8 atomic.Int64
	// UsageWriteFailures counts usage records the log could not append — one
	// per failed record, the refusal record and the forwarded-request record
	// alike. A write failure is never swallowed: it moves this counter and
	// warns one correlated line per failed record (T3).
	UsageWriteFailures atomic.Int64
	// UsageRotationFailures counts the rotations the usage logger could not
	// complete, by the delta the relay observed: a rotation failure is a
	// process-level fact, counted and warned once when it changes, never once
	// per request (T3).
	UsageRotationFailures atomic.Int64
	// MetricsStateWriteFailures counts the metrics-state snapshots the store
	// could not write (T3): one per save the persistence pump attempted and
	// failed. A failed save is never swallowed — it moves this counter and
	// warns one line naming the path and the cause — and never blocks a
	// request: the pump runs on its own goroutine.
	MetricsStateWriteFailures atomic.Int64
}

// Server proxies one upstream under one gate's limits.
type Server struct {
	gate     gates.Gate
	upstream *url.URL
	client   *http.Client

	// slotsMu guards the live concurrency state that a reload may replace while
	// requests are in flight. Held tokens are counted rather than attached to
	// fixed-size channels, so the in-flight total survives a reload: lowering
	// maxConcurrent can refuse new admissions without invalidating tokens
	// already held by forwarded requests.
	slotsMu sync.Mutex
	limits  gates.Limits
	// slotsMax is the current global bound (0 = unstated/unmetered) and
	// slotTTL the current lease ceiling for newly admitted requests.
	slotsMax int
	slotTTL  time.Duration
	// queueWaitMs is how long a request may wait for a slot (0 = instant
	// refusal) and maxQueued how many requests may wait at once (0 = no
	// queueing): the stated defaults apply when the limits state neither.
	queueWaitMs int
	maxQueued   int
	// perModelCap is the uniform per-model cap in force (0 = no per-model cap:
	// every model is bounded by the global queue alone). It reserves nothing: a
	// request naming a model holds one token of that model's dynamically created
	// bucket AND one queue token, so the global queue stays the hard total.
	perModelCap int
	// modelHeld counts the in-flight requests per normalized model name, the
	// dynamic bucket the uniform cap is enforced on. The count is tracked even
	// while no cap is in force, so a reload that states a cap counts requests
	// already in flight for that model. A name that normalizes to empty is
	// never counted: such a request is bounded by the global queue alone.
	modelHeld map[string]int
	// globalHeld counts the requests currently holding a global token.
	globalHeld int

	// waiters are the requests that found their bounds full and are waiting
	// for a slot instead of being refused at once, in arrival order. waiterSeq
	// numbers arrivals so the queue order is explicit.
	waiters   []*slotWaiter
	waiterSeq uint64

	// perCaller is swapped atomically when a reload changes
	// requestsPerMinute; an unchanged rate keeps the same limiter (and its
	// caller buckets) in place.
	perCaller atomic.Pointer[ratelimit.Limiter]
	// usage is the usage log as configured: nil when Config.Usage named none,
	// and never driven directly — every write site goes through usageLog(),
	// which substitutes the no-op for an unset (or typed-nil) value.
	usage UsageLog
	// usageEnabled reports whether a real usage log is configured (New's
	// isNilUsage read of Config.Usage). Capture exists only for a real log, so
	// the no-op that stands in for telemetry off enables no capture: a process
	// with telemetry off captures nothing and counts nothing exactly as before.
	usageEnabled bool
	// lastRotationFailures is the rotation-failure count observed at the last
	// usage write: the delta above it is what the relay counts and warns, so a
	// rotation failure surfaces once, not once per request.
	lastRotationFailures atomic.Int64
	budget               *budget.Guard
	retry                Retry
	requestTimeout       time.Duration
	// streamIdleTimeout bounds how long a negotiated SSE stream may produce no
	// byte before the relay aborts it (0 = disabled). The command states the
	// default; the relay's own zero value stays disabled, like Retry's.
	streamIdleTimeout time.Duration
	warn              func(format string, args ...any)
	// afterTTL schedules the slot-TTL release. It is a field so a test can
	// drive the TTL path deterministically instead of sleeping.
	afterTTL func(d time.Duration, release func()) (cancel func())
	Metrics  Metrics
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
		// The header wait is bounded by default (S7/F2): an unset value takes
		// the stated default instead of serving unbounded, so an upstream that
		// accepts and never answers releases its slot within a known wait.
		// An explicit value — the environment override — wins. A
		// caller-supplied Transport owns its own timeout and is never touched
		// here.
		responseHeaderTimeout := cfg.ResponseHeaderTimeout
		if responseHeaderTimeout <= 0 {
			responseHeaderTimeout = DefaultResponseHeaderTimeout
		}
		transport = &http.Transport{
			Proxy:               nil,
			MaxIdleConnsPerHost: 8,
			// A hand-built transport does not inherit HTTP/2 from
			// http.DefaultTransport: without this it negotiates HTTP/1.1,
			// and the provider's models endpoint reproducibly answered 400
			// on that hop while the same request over HTTP/2 answered 200.
			ForceAttemptHTTP2: true,
			// Streaming must not be held back by a client-side timeout: the
			// bound covers the response headers only, so a stream that starts
			// headers promptly runs to its end; what bounds a header-less
			// upstream is this wait and the gate's slot TTL.
			ResponseHeaderTimeout: responseHeaderTimeout,
			DisableCompression:    true,
		}
	}

	if cfg.Retry.MaxRetries < 0 {
		return nil, fmt.Errorf("retry maxRetries must be >= 0, got %d", cfg.Retry.MaxRetries)
	}
	if cfg.StreamIdleTimeout < 0 {
		return nil, fmt.Errorf("stream idle timeout must be >= 0, got %s", cfg.StreamIdleTimeout)
	}
	retry := cfg.Retry
	if retry.RetryAfterCap <= 0 {
		retry.RetryAfterCap = defaultRetryAfterCap
	}

	limits := cloneLimits(cfg.Gate.Limits)
	// The per-model subdivision travels with the gate, like every other limit:
	// it may only subdivide the declared global gate, never exceed it. A request
	// naming a model holds one token of that model's bucket and one global token,
	// so the whole stays the hard bound on what is forwarded upstream.
	if err := validateLimits(limits); err != nil {
		return nil, err
	}

	server := &Server{
		gate:              cfg.Gate,
		upstream:          cfg.Upstream,
		client:            &http.Client{Transport: transport},
		limits:            limits,
		slotsMax:          limitOrZero(limits.MaxConcurrent),
		slotTTL:           slotTTL(limits.SlotTTLSecs),
		perModelCap:       limitOrZero(limits.MaxConcurrentPerModel),
		modelHeld:         make(map[string]int),
		queueWaitMs:       queueWaitMsInForce(limits.QueueWaitMs),
		maxQueued:         maxQueuedInForce(limits.MaxQueued),
		retry:             retry,
		requestTimeout:    cfg.RequestTimeout,
		streamIdleTimeout: cfg.StreamIdleTimeout,
		warn:              cfg.Warn,
		afterTTL:          defaultAfterTTL,
	}
	if server.warn == nil {
		server.warn = log.Printf
	}
	server.perCaller.Store(ratelimit.New(limitOrZero(limits.RequestsPerMinute)))
	server.usage = cfg.Usage
	// One read of the configured log decides everything downstream: an unset
	// interface or a typed nil both name no log, so the relay drives the no-op
	// in its place and enables no capture (advisory
	// R2-usage-interface-typed-nil).
	server.usageEnabled = !isNilUsage(server.usage)
	server.budget = cfg.Budget
	return server, nil
}

// validateLimits applies the rules a complete limits object must satisfy:
// every stated number is at least 1, and a stated per-model cap needs a stated
// maxConcurrent it may not exceed. New and ApplyLimits share it so a reloaded
// object is held to exactly the startup rules.
func validateLimits(limits gates.Limits) error {
	fields := []struct {
		name  string
		value *int
	}{
		{"maxConcurrent", limits.MaxConcurrent},
		{"requestsPerMinute", limits.RequestsPerMinute},
		{"slotTtlSecs", limits.SlotTTLSecs},
		{"maxConcurrentPerModel", limits.MaxConcurrentPerModel},
	}
	for _, field := range fields {
		if field.value != nil && *field.value < 1 {
			return fmt.Errorf("limit %s must be >= 1, got %d", field.name, *field.value)
		}
	}
	// queueWaitMs states a duration and maxQueued a queue size: 0 is a
	// meaningful statement (instant refusal, no queueing), so their rule is
	// >= 0 rather than the >= 1 the concurrency numbers carry.
	queueFields := []struct {
		name  string
		value *int
	}{
		{"queueWaitMs", limits.QueueWaitMs},
		{"maxQueued", limits.MaxQueued},
	}
	for _, field := range queueFields {
		if field.value != nil && *field.value < 0 {
			return fmt.Errorf("limit %s must be >= 0, got %d", field.name, *field.value)
		}
	}
	if limits.MaxConcurrentPerModel != nil {
		if limits.MaxConcurrent == nil {
			return errors.New("maxConcurrentPerModel requires the gate to state maxConcurrent: a subdivision needs the whole it subdivides")
		}
		if *limits.MaxConcurrentPerModel > *limits.MaxConcurrent {
			return fmt.Errorf("maxConcurrentPerModel %d is above the gate's maxConcurrent %d: a subdivision may not exceed the whole it subdivides", *limits.MaxConcurrentPerModel, *limits.MaxConcurrent)
		}
	}
	return nil
}

// cloneLimits copies a limits object so a caller cannot mutate the numbers in
// force through a shared pointer.
func cloneLimits(limits gates.Limits) gates.Limits {
	cloned := limits
	cloned.MaxConcurrent = cloneInt(limits.MaxConcurrent)
	cloned.RequestsPerMinute = cloneInt(limits.RequestsPerMinute)
	cloned.SlotTTLSecs = cloneInt(limits.SlotTTLSecs)
	cloned.QueueWaitMs = cloneInt(limits.QueueWaitMs)
	cloned.MaxQueued = cloneInt(limits.MaxQueued)
	cloned.MaxConcurrentPerModel = cloneInt(limits.MaxConcurrentPerModel)
	return cloned
}

func cloneInt(value *int) *int {
	if value == nil {
		return nil
	}
	copied := *value
	return &copied
}

// Limits reports the numbers currently in force, as a copy.
func (s *Server) Limits() gates.Limits {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	return cloneLimits(s.limits)
}

// ApplyLimits replaces the limits in force without touching the listener or the
// tokens already held by in-flight requests. Validation follows New's rules; an
// invalid object is refused and leaves every number in force unchanged.
//
// Concurrency accounting is a count of held tokens, not fixed-size channels, so
// a reload has one explicit rule for tokens held across a change: already-held
// tokens are honoured to completion and keep counting against the new bounds.
// If maxConcurrent or the per-model cap is lowered below the number of requests
// already in flight, no new request is admitted on that bound until enough
// in-flight requests finish to bring the held count below the new cap. That
// keeps every admission made under the new bound within it without dropping a
// request already forwarded. Raising a bound takes effect at once.
//
// A reload that states no maxConcurrentPerModel leaves every model bounded by
// the global queue alone; a reload that states a cap starts enforcing
// immediately, counting requests already in flight for each model against its
// bucket (the bucket count is tracked even while no cap is in force). A changed
// requestsPerMinute installs a fresh limiter (so each caller's rolling window
// starts fresh under the new budget); an unchanged rate keeps the existing limiter and
// its buckets. A new slot TTL applies to requests admitted after the reload;
// tokens already held keep the TTL they were admitted with.
func (s *Server) ApplyLimits(limits gates.Limits) error {
	limits = cloneLimits(limits)
	if err := validateLimits(limits); err != nil {
		return err
	}
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	oldRPM := limitOrZero(s.limits.RequestsPerMinute)
	newRPM := limitOrZero(limits.RequestsPerMinute)
	s.limits = limits
	s.slotsMax = limitOrZero(limits.MaxConcurrent)
	s.slotTTL = slotTTL(limits.SlotTTLSecs)
	s.perModelCap = limitOrZero(limits.MaxConcurrentPerModel)
	s.queueWaitMs = queueWaitMsInForce(limits.QueueWaitMs)
	s.maxQueued = maxQueuedInForce(limits.MaxQueued)
	if oldRPM != newRPM {
		s.perCaller.Store(ratelimit.New(newRPM))
	}
	// A raised bound may make a queued waiter satisfiable: the wake runs on
	// every reload exactly as it runs on every release, so no wake is lost.
	// The new queue fields apply to requests arriving from now on; a waiter
	// already queued keeps the window it queued with.
	s.wakeWaitersLocked()
	return nil
}

// defaultAfterTTL arms the slot TTL with a real timer and hands back the
// cancel function that stops it when the request finishes on its own.
func defaultAfterTTL(d time.Duration, release func()) (cancel func()) {
	timer := time.AfterFunc(d, release)
	return func() { timer.Stop() }
}

// ServeHTTP routes only the known paths and meters every one of them.
func (s *Server) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	started := time.Now()
	// The correlation id is resolved once and travels on every answer the relay
	// gives, relay-authored errors and forwarded answers alike. A forwarded
	// answer re-sets it on top of the copied upstream headers in forward.
	requestID := requestIDFor(r)
	w.Header().Set("X-Request-Id", requestID)

	if !isServed(r.URL.Path) {
		writeOpenAIError(w, http.StatusNotFound, "unknown_path", fmt.Sprintf("%s is not proxied by this relay", r.URL.Path))
		return
	}

	s.Metrics.Requests.Add(1)

	caller := meteringKey(r)
	limiter := s.perCaller.Load()

	// The model is derived from a bounded peek of the body before admission,
	// so the model's dynamic bucket can be chosen without a second full body
	// read. The peek is unconditional — whether or not a per-model cap is in
	// force — because the bucket counts are tracked either way, so a reload
	// that states a cap enforces it against requests already in flight. The
	// peeked prefix is re-wrapped over the rest of the body, so the wire body
	// is still read exactly once. Rate and concurrency now share this one
	// admission path; a rate refusal still omits model from its usage record,
	// exactly as the baseline did.
	model := ""
	if r.Body != nil {
		model, r.Body = peekModel(r)
	}

	result := s.admitSlot(model, caller, limiter, r.Context())
	// Only an admitted request spent a rate admission; refunding on a refusal that
	// never consumed one would hand the caller a free admission.
	refundRate := func() {
		if result.rateConsumed {
			limiter.RefundID(caller, result.rateID)
		}
	}
	switch {
	case result.cancelled:
		// The caller left while queued: it holds no slot, is never forwarded,
		// and leaks no count. The rate admission spent on admission is returned —
		// a departure spends nothing upstream, exactly like a refusal.
		refundRate()
		return
	case result.refusal:
		if result.rateRefusal {
			s.Metrics.RejectedRate.Add(1)
			// A rate refusal keeps its honest remaining wait for a window slot,
			// whether it refused at once, on a full queue or when its wait expired.
			if header := retryAfterHeader(limiter.RetryAfter(caller)); header != "" {
				w.Header().Set("Retry-After", header)
			}
			s.recordRefusal(r, started, "rate_limit", http.StatusTooManyRequests, caller, requestID, "", result.queueWaitMillis)
			writeOpenAIError(w, http.StatusTooManyRequests, "rate_limit_exceeded", "per-minute budget for this caller is spent")
			return
		}
		s.Metrics.RejectedBusy.Add(1)
		refundRate()
		// A concurrency refusal says when to come back: whole seconds, at least
		// 1, for the wait window still ahead of the caller.
		if header := concurrencyRetryAfter(result.retryAfterMs); header != "" {
			w.Header().Set("Retry-After", header)
		}
		// The refusal names the bound that refused: a model's own pool reads as
		// that model (concurrency:<model>), and the global queue reads as the
		// global bound (concurrency), whoever the request named.
		s.recordRefusal(r, started, result.bound.reason, http.StatusTooManyRequests, caller, requestID, model, result.queueWaitMillis)
		writeOpenAIError(w, http.StatusTooManyRequests, "concurrency_limit", result.bound.message)
		return
	}
	defer result.release()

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
			refundRate()
			s.recordRefusal(r, started, "budget_state", http.StatusServiceUnavailable, caller, requestID, model, result.queueWaitMillis)
			writeOpenAIError(w, http.StatusServiceUnavailable, "budget_state_unavailable", fmt.Sprintf("the image budget cannot be recorded, so nothing was forwarded: %v", err))
			return
		}
		if !decision.Allowed {
			s.Metrics.RejectedBudget.Add(1)
			refundRate()
			s.recordRefusal(r, started, decision.Kind, http.StatusTooManyRequests, caller, requestID, model, result.queueWaitMillis)
			writeOpenAIError(w, http.StatusTooManyRequests, refusalCode(decision.Kind), decision.Message)
			return
		}
	}

	s.forward(w, r, caller, result.release, result.abort, model, requestID, result.queueWaitMillis)
}

// recordRefusal logs a request the relay refused before it reached the
// upstream. A refusal is a failure with no tokens: leaving it out of the log
// would understate the failure rate and hide the relay's own load. The record
// carries the request's correlation id, the milliseconds it spent in the
// admission queue when it waited (0 when it never did, which omits the field),
// and the model the admission path read from the body when it read one (""
// omits the field). With no usage log configured the record flows to the no-op
// UsageLog, which discards it: nothing is counted and nothing is logged, exactly
// as before.
func (s *Server) recordRefusal(r *http.Request, started time.Time, reason string, status int, caller string, requestID string, model string, queueWaitMillis int) {
	s.writeUsage(telemetry.Record{
		Timestamp: started.UTC(),
		Path:      r.URL.Path,
		RequestID: requestID,
		// A refusal is always answered: the refusal status always travels.
		Status:          &status,
		QueueWaitMillis: queueWaitMillis,
		DurationMillis:  time.Since(started).Milliseconds(),
		Model:           model,
		Rejected:        reason,
		Caller:          caller,
	},
		failureField{"request_id", requestID},
		failureField{"model", model},
		failureField{"caller", caller},
		failureField{"path", r.URL.Path},
	)
}

// writeUsage appends one usage record and reports its failures instead of
// swallowing them (ODD nan-failure-observability T3): a failed write moves
// nan_proxy_usage_write_failures_total and warns exactly one correlated line
// for the failed record, carrying the correlation fields the call site applies
// and a cause that never carries a record body or a credential. After every
// write the observed rotation-failure delta is surfaced too, once when it
// changes — a rotation failure is a process-level fact, never a line per
// request.
func (s *Server) writeUsage(record telemetry.Record, corr ...failureField) {
	err := s.usageLog().Write(record)
	if err != nil {
		s.Metrics.UsageWriteFailures.Add(1)
		s.warnFailure("usage log write failed", append(corr, failureField{"cause", failureCause(err)})...)
	}
	s.noteRotationFailures()
}

// noteRotationFailures surfaces the rotations the usage logger could not
// complete: the delta since the last observation is counted once and warned
// once, never per request. The line carries no request fields — a rotation is
// a fact about the process, not about a request.
func (s *Server) noteRotationFailures() {
	current := s.usageLog().RotationFailures()
	for {
		previous := s.lastRotationFailures.Load()
		if current <= previous {
			return
		}
		if s.lastRotationFailures.CompareAndSwap(previous, current) {
			s.Metrics.UsageRotationFailures.Add(current - previous)
			s.warnFailure("usage log rotation failed",
				failureField{"rotation_failures_total", strconv.FormatInt(current, 10)})
			return
		}
	}
}

// usageLog is the log in force: the configured log when a real one is,
// noopUsageLog otherwise — an unset (or typed-nil) Config.Usage never reaches
// a writer, so no site drives a nil writer and a caller that forgets a guard
// can neither enable capture nor panic.
func (s *Server) usageLog() UsageLog {
	if s.usageEnabled {
		return s.usage
	}
	return noopUsageLog{}
}

// failureCause renders an error as the single-token cause value of a failure
// line: whitespace collapses to underscores so the key=value shape keeps one
// token per field. The error text carries only the file's own facts — a path
// and an errno — never a record body or a credential.
func failureCause(err error) string {
	return strings.Join(strings.Fields(err.Error()), "_")
}

// slotBound is the limit a concurrency refusal hit, in the shape the refusal and
// its telemetry already travel in: the reason names the exact bound, and the
// message states the number it enforces.
type slotBound struct {
	reason  string
	message string
}

// acquireSlot is the non-blocking admission attempt: it takes the concurrency
// one request needs when its bounds are satisfiable right now, and refuses at
// once when they are not. There is one physical queue of maxConcurrent tokens,
// and the uniform per-model cap is a cap on every model name, never a
// reservation: a request naming a model holds one token of that model's
// dynamically created bucket AND one queue token, while any other model —
// including one whose body named no readable model — holds one queue token
// alone. The queue token therefore keeps total in flight at or below the whole,
// and one model's bucket keeps a burst of that model from occupying global
// capacity another model needs.
//
// ServeHTTP's bounded path is admitSlot: this attempt first, and the queue the
// attempt's refusal opened when a bound is full. The bucket token is taken first
// so a refusal by the model's own cap never spends a queue token, and a queue
// refusal hands the bucket token back. The TTL guarantees every token comes back
// even if the upstream never finishes, and release is idempotent, so the TTL and
// the request's own deferred release return the same tokens exactly once.
func (s *Server) acquireSlot(model string) (func(), *slotBound, bool) {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	if bound := s.fullBoundLocked(model); bound != nil {
		return nil, bound, false
	}
	// The abort handle is not part of this helper's contract: it fills slots for
	// bound accounting, never forwards a request whose reclaim must cancel.
	release, _ := s.countAdmissionLocked(model)
	return release, nil, true
}

// fullBoundLocked reports the bound that is full for model, or nil when every
// bound it may use is satisfiable. The bounds are checked in order: the model's
// own bucket (a named model spends its cap first, whenever a cap is in force),
// then the global queue (the second bound every request must pass, named or
// not). Checking every bound before counting anything means a refusal never
// spends a token of any pool. A request naming no model — or a name that
// normalizes to empty — passes the global queue alone: it is never counted in
// a bucket, so it never meets a per-model bound.
func (s *Server) fullBoundLocked(model string) *slotBound {
	if model != "" && s.perModelCap > 0 {
		if normalized := gates.NormalizeModelName(model); normalized != "" {
			if s.modelHeld[normalized] >= s.perModelCap {
				return &slotBound{
					reason:  "concurrency:" + normalized,
					message: fmt.Sprintf("up to %d concurrent requests for model %s", s.perModelCap, normalized),
				}
			}
		}
	}
	if s.slotsMax > 0 && s.globalHeld >= s.slotsMax {
		return &slotBound{
			reason:  "concurrency",
			message: fmt.Sprintf("up to %d requests may run at once", s.slotsMax),
		}
	}
	return nil
}

// leaseAbort is one admission's abort handle: the generation's TTL timer fires
// it when the lease is reclaimed, cancelling the in-flight upstream request the
// generation's holder is running (S3). Every admission creates a fresh handle,
// so a reclaimed generation can never abort a later lease that reused the slot —
// the next admission's handle is a different one, and the reclaimed generation's
// handle is already fired. The handle is set by the request goroutine and fired
// by the TTL timer, so it is guarded; a generation reclaimed before the request
// ties itself to it aborts on sight.
type leaseAbort struct {
	mu     sync.Mutex
	cancel context.CancelFunc
	fired  bool
}

// set ties the handle to the request's cancel. If the generation was already
// reclaimed, the cancel fires at once so the request ends instead of running on
// a lease that no longer exists.
func (a *leaseAbort) set(cancel context.CancelFunc) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.fired {
		cancel()
		return
	}
	a.cancel = cancel
}

// fire aborts the tied request and marks the generation reclaimed: a later set
// aborts on sight, and a second fire is a no-op, so the idempotent release and
// a repeated TTL expiry never abort twice.
func (a *leaseAbort) fire() {
	a.mu.Lock()
	defer a.mu.Unlock()
	a.fired = true
	if a.cancel != nil {
		a.cancel()
	}
}

// countAdmissionLocked counts one admission — the global token, and the bucket
// token when the request names a model that normalizes to a non-empty name —
// and arms the slot TTL for it. The bucket count is tracked even while no cap
// is in force, so a reload that later states a cap counts requests already in
// flight. The release it returns is idempotent and wakes the queue, so a
// request's own deferred release, a TTL expiry and a repeated release return
// the same tokens exactly once and never lose a wake. The abort it returns is
// the generation's own handle: the TTL timer fires it before the release, so a
// reclaimed lease cancels the in-flight request it was holding, while the
// ordinary release never does — a retry hand-off, which releases and re-acquires
// mid-request, is therefore never aborted by its own release. It runs under
// slotsMu.
func (s *Server) countAdmissionLocked(model string) (func(), *leaseAbort) {
	s.globalHeld++
	// The bucket is keyed by the normalized model name, so every alias of a
	// model spends the same count. The name is captured at admission: a reload
	// never re-points a held request's tokens. A name that normalizes to empty
	// is never counted in a bucket — it is bounded by the global queue alone,
	// exactly like a request naming no model — so the release below, which
	// only decrements non-empty names, can never leak an empty-name bucket.
	normalized := ""
	if model != "" {
		normalized = gates.NormalizeModelName(model)
		if normalized != "" {
			s.modelHeld[normalized]++
		}
	}
	ttl := s.slotTTL

	var once sync.Once
	release := func() {
		once.Do(func() {
			s.slotsMu.Lock()
			defer s.slotsMu.Unlock()
			if s.globalHeld > 0 {
				s.globalHeld--
			}
			if normalized != "" {
				if s.modelHeld[normalized] > 0 {
					s.modelHeld[normalized]--
				}
				if s.modelHeld[normalized] == 0 {
					delete(s.modelHeld, normalized)
				}
			}
			s.wakeWaitersLocked()
		})
	}
	if ttl > 0 {
		abort := &leaseAbort{}
		// The reclaim aborts the in-flight request before returning the capacity:
		// the lease is gone, so the request holding it is done. The abort is this
		// generation's own handle, so it can never reach a later lease.
		cancel := s.afterTTL(ttl, func() {
			abort.fire()
			release()
		})
		return func() { cancel(); release() }, abort
	}
	return release, &leaseAbort{}
}

// admissionBlock is the reason one request cannot be admitted right now:
// either the concurrency bound is full, or its caller's rolling 60 s window is
// full. Both are checked together so a request spends neither admission until
// both bounds are satisfiable.
type admissionBlock struct {
	bound       *slotBound    // non-nil when a concurrency bound is full
	rateBlocked bool          // true when the caller's rolling window is full
	rateWait    time.Duration // honest wait for a window slot (0 when not rate-blocked)
}

// admissionBlockLocked checks both bounds without consuming anything. It runs
// under slotsMu; the concurrency bounds are checked first so a request whose
// model or the global queue is full is reported as a concurrency wait even if
// its rate window is also full.
func (s *Server) admissionBlockLocked(model, caller string, limiter *ratelimit.Limiter) admissionBlock {
	if bound := s.fullBoundLocked(model); bound != nil {
		return admissionBlock{bound: bound}
	}
	if limiter != nil && limiter.Enabled() {
		if wait := limiter.RetryAfter(caller); wait > 0 {
			return admissionBlock{rateBlocked: true, rateWait: wait}
		}
	}
	return admissionBlock{}
}

// admitted is one successful admission: the idempotent release, the generation's
// abort handle, whether a rate admission was spent (and is therefore refundable
// on a later refusal), and the identity of that admission so the refund returns
// exactly it.
type admitted struct {
	release      func()
	abort        *leaseAbort
	rateConsumed bool
	rateID       uint64
}

// tryAdmitLocked is the non-blocking admission attempt: both bounds must be
// satisfiable before either admission is consumed, so a concurrency refusal never
// spends a rate admission and a rate refusal never spends a slot. It runs under
// slotsMu so the rate admission and the concurrency count are taken atomically.
func (s *Server) tryAdmitLocked(model, caller string, limiter *ratelimit.Limiter) (admitted, admissionBlock) {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	block := s.admissionBlockLocked(model, caller, limiter)
	if block.bound != nil || block.rateBlocked {
		return admitted{}, block
	}
	rateConsumed := false
	rateID := uint64(0)
	if limiter != nil && limiter.Enabled() {
		ok, id := limiter.AllowID(caller)
		if !ok {
			return admitted{}, admissionBlock{rateBlocked: true, rateWait: limiter.RetryAfter(caller)}
		}
		rateConsumed = true
		rateID = id
	}
	release, abort := s.countAdmissionLocked(model)
	return admitted{release: release, abort: abort, rateConsumed: rateConsumed, rateID: rateID}, admissionBlock{}
}

// slotResult is what one bounded admission attempt produced.
type slotResult struct {
	// release is the slot holder's release, set when admitted. It is idempotent
	// and wakes the queue, so the deferred release and any TTL expiry return the
	// same tokens exactly once.
	release func()
	// abort is the admitted generation's abort handle, set when admitted: the
	// generation's TTL reclaim fires it to cancel the in-flight request. It is
	// nil on a refusal or a cancellation, which hold no slot.
	abort *leaseAbort
	// rateConsumed reports whether a rate admission was spent on admission and must
	// be refunded if the request is later cancelled or refused.
	rateConsumed bool
	// rateID is the identity of the spent admission, so the refund returns exactly
	// the admission this request took and not another request's newest one.
	rateID uint64
	// refusal reports a bound refusal: instant, queue-full or expired wait.
	refusal bool
	// rateRefusal distinguishes a rate-window refusal (429 rate_limit_exceeded
	// with an honest wait for a window slot) from a concurrency refusal.
	rateRefusal bool
	// bound is the concurrency bound that refused, set on concurrency refusals.
	bound *slotBound
	// cancelled reports the request's client left while it was queued: it holds
	// no slot, is never forwarded and leaks no count.
	cancelled bool
	// retryAfterMs is the wait window still ahead of the caller at a concurrency
	// refusal: the full queueWaitMs of an instant or queue-full refusal, and 0
	// once the wait has expired.
	retryAfterMs int
	// queueWaitMillis is how many milliseconds the request spent in the
	// admission queue before this admission or before the wait-expiry refusal
	// that produced this result (0 when the request never waited). It is what
	// the usage record carries as queue_wait_ms.
	queueWaitMillis int
}

// admitSlot is the bounded admission path ServeHTTP uses: the non-blocking
// attempt first, and when either a concurrency bound or the caller's rolling
// window is full, a wait bounded by queueWaitMs and capped by maxQueued instead
// of a refusal at once. A request waits only for the bounds it needs — its
// model's cap when the model is listed, the global cap, and its caller's window
// slot — and nothing is consumed while it waits. Among satisfiable waiters
// admission is in arrival order, and a waiter blocked only by its own model's
// cap or its own caller's window never blocks another waiter whose bounds are
// satisfiable.
//
// A request arriving when maxQueued requests are already waiting is refused at
// once, and a stated 0 in either field refuses at once as well. A queued
// request whose client goes away leaves the queue promptly, holds no slot and is
// never forwarded. The slot TTL applies only to admitted requests.
func (s *Server) admitSlot(model, caller string, limiter *ratelimit.Limiter, ctx context.Context) slotResult {
	admission, block := s.tryAdmitLocked(model, caller, limiter)
	if admission.release != nil {
		return slotResult{release: admission.release, abort: admission.abort, rateConsumed: admission.rateConsumed, rateID: admission.rateID}
	}

	s.slotsMu.Lock()
	queueWaitMs, maxQueued := s.queueWaitMs, s.maxQueued
	if queueWaitMs <= 0 || maxQueued <= 0 || len(s.waiters) >= maxQueued {
		// No queueing (the stated zeros), or the queue is full: refuse at once.
		// The block is the current one, so a rate refusal still carries its
		// honest remaining wait for a window slot.
		s.slotsMu.Unlock()
		return slotResult{
			refusal:      true,
			rateRefusal:  block.rateBlocked,
			bound:        block.bound,
			retryAfterMs: max(queueWaitMs, 0),
		}
	}
	waiter := &slotWaiter{
		model:    model,
		caller:   caller,
		seq:      s.waiterSeq,
		state:    slotWaiting,
		block:    block,
		skipRate: limiter == nil,
		ready:    make(chan struct{}),
	}
	// A rate wait is woken when the window frees a slot, not only on a slot release.
	s.scheduleRateWakeLocked(waiter, block.rateWait)
	s.waiterSeq++
	s.waiters = append(s.waiters, waiter)
	s.slotsMu.Unlock()
	s.Metrics.Queued.Add(1)
	// The wait is measured from the moment the request joined the queue, and
	// rendered for the usage record on every outcome that leaves the queue
	// through admission or wait expiry — the two paths a record is written for.
	queuedAt := time.Now()

	timer := time.NewTimer(time.Duration(queueWaitMs) * time.Millisecond)
	defer timer.Stop()
	select {
	case <-waiter.ready:
		// ready is closed only on admission, under slotsMu, after the state and
		// the release were set — so the admission is observed here exactly once.
		return slotResult{
			release:         waiter.release,
			abort:           waiter.abort,
			rateConsumed:    waiter.rateConsumed,
			rateID:          waiter.rateID,
			queueWaitMillis: waitedMillis(queuedAt),
		}
	case <-timer.C:
		s.slotsMu.Lock()
		switch waiter.state {
		case slotWaiting:
			waiter.state = slotRefused
			s.removeWaiterLocked(waiter)
			s.slotsMu.Unlock()
			return slotResult{
				refusal:         true,
				rateRefusal:     waiter.block.rateBlocked,
				bound:           waiter.block.bound,
				queueWaitMillis: waitedMillis(queuedAt),
			}
		case slotAdmitted:
			// Admitted a moment before the window closed: the wait served its
			// purpose, and the request is forwarded.
			release, abort, rateConsumed, rateID := waiter.release, waiter.abort, waiter.rateConsumed, waiter.rateID
			s.slotsMu.Unlock()
			return slotResult{
				release:         release,
				abort:           abort,
				rateConsumed:    rateConsumed,
				rateID:          rateID,
				queueWaitMillis: waitedMillis(queuedAt),
			}
		default:
			// The client left a moment earlier: the cancellation branch owns it.
			s.slotsMu.Unlock()
			return slotResult{cancelled: true}
		}
	case <-ctx.Done():
		s.slotsMu.Lock()
		switch waiter.state {
		case slotWaiting:
			waiter.state = slotCancelled
			s.removeWaiterLocked(waiter)
			s.slotsMu.Unlock()
			return slotResult{cancelled: true}
		case slotAdmitted:
			release, abort, rateConsumed, rateID := waiter.release, waiter.abort, waiter.rateConsumed, waiter.rateID
			s.slotsMu.Unlock()
			// Admitted a moment before the client left: hand the slot straight
			// back so nothing is held for a caller that is gone.
			release()
			return slotResult{cancelled: true, rateConsumed: rateConsumed, rateID: rateID, abort: abort}
		default:
			s.slotsMu.Unlock()
			return slotResult{cancelled: true}
		}
	}
}

// wakeWaiters admits every waiter whose bounds are now satisfiable, from the
// rate-window timer that needs no slotsMu held by the caller.
func (s *Server) wakeWaiters() {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	s.wakeWaitersLocked()
}

// scheduleRateWakeLocked sets the timer that wakes a rate-blocked waiter when
// its caller's window can free a slot. It runs under slotsMu.
func (s *Server) scheduleRateWakeLocked(waiter *slotWaiter, wait time.Duration) {
	if wait <= 0 {
		return
	}
	if waiter.rateTimer != nil {
		waiter.rateTimer.Stop()
	}
	waiter.rateTimer = time.AfterFunc(wait, s.wakeWaiters)
}

// stopRateTimerLocked stops a waiter's rate-window wake once it leaves the queue.
// It runs under slotsMu.
func (s *Server) stopRateTimerLocked(waiter *slotWaiter) {
	if waiter.rateTimer != nil {
		waiter.rateTimer.Stop()
		waiter.rateTimer = nil
	}
}

// wakeWaitersLocked admits every waiter whose bounds are now satisfiable, in
// arrival order, and leaves the rest waiting: a waiter blocked only by its own
// model's cap or its caller's window never blocks a waiter for another model or
// caller whose bounds are free. It runs under slotsMu — from a release, from
// ApplyLimits and from the rate-window timer — so every event scans the whole
// queue and no wake is lost.
func (s *Server) wakeWaitersLocked() {
	if len(s.waiters) == 0 {
		return
	}
	limiter := s.perCaller.Load()
	stillWaiting := s.waiters[:0]
	for _, waiter := range s.waiters {
		if waiter.state != slotWaiting {
			continue
		}
		// A retry re-acquires only the concurrency slot; its rate admission was
		// spent on the initial admission. Never meter it on wake against the
		// synthetic empty caller key.
		waiterLimiter := limiter
		if waiter.skipRate {
			waiterLimiter = nil
		}
		block := s.admissionBlockLocked(waiter.model, waiter.caller, waiterLimiter)
		if block.bound != nil || block.rateBlocked {
			waiter.block = block
			if block.rateBlocked {
				s.scheduleRateWakeLocked(waiter, block.rateWait)
			}
			stillWaiting = append(stillWaiting, waiter)
			continue
		}
		rateConsumed := false
		rateID := uint64(0)
		if waiterLimiter != nil && waiterLimiter.Enabled() {
			ok, id := waiterLimiter.AllowID(waiter.caller)
			if !ok {
				waiter.block = admissionBlock{rateBlocked: true, rateWait: waiterLimiter.RetryAfter(waiter.caller)}
				s.scheduleRateWakeLocked(waiter, waiter.block.rateWait)
				stillWaiting = append(stillWaiting, waiter)
				continue
			}
			rateConsumed = true
			rateID = id
		}
		s.stopRateTimerLocked(waiter)
		waiter.state = slotAdmitted
		waiter.release, waiter.abort = s.countAdmissionLocked(waiter.model)
		waiter.rateConsumed = rateConsumed
		waiter.rateID = rateID
		close(waiter.ready)
	}
	s.waiters = stillWaiting
}

// removeWaiterLocked drops one waiter from the queue, keeping the arrival order
// of the rest exact. It is a no-op when the waiter already left the queue —
// admitted by a wake that raced the timeout or the cancellation.
func (s *Server) removeWaiterLocked(waiter *slotWaiter) {
	s.stopRateTimerLocked(waiter)
	for i, current := range s.waiters {
		if current == waiter {
			s.waiters = append(s.waiters[:i], s.waiters[i+1:]...)
			return
		}
	}
}

// slotWaitState is where one waiter stands in the queue.
type slotWaitState int

const (
	slotWaiting   slotWaitState = iota // in the queue, waiting for a bound to free
	slotAdmitted                       // a release, reload or freed window slot handed it the slot
	slotRefused                        // its wait expired
	slotCancelled                      // its client left while queued
)

// slotWaiter is one request waiting for the concurrency bound(s) or its
// caller's window slot. Nothing is consumed while it waits: it holds no slot
// and no rate admission, and only an admitted waiter is counted. Every transition of
// state happens under slotsMu, so the queue order and the counts stay exact.
type slotWaiter struct {
	model        string
	caller       string
	seq          uint64
	state        slotWaitState
	block        admissionBlock // the bound that made it wait, refreshed on each wake
	release      func()         // set on admission: the release a held request would hold
	abort        *leaseAbort    // set on admission: the generation's abort handle
	rateConsumed bool           // set on admission when a rate admission was spent
	rateID       uint64         // the identity of the spent admission, refunded by RefundID
	skipRate     bool           // true for retry re-admissions: the rate admission was already spent
	rateTimer    *time.Timer    // rate-window wake for a rate-blocked waiter
	ready        chan struct{}
}

// queuedWaiters reports how many requests are waiting for a slot right now.
func (s *Server) queuedWaiters() int {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	return len(s.waiters)
}

// globalInFlight reports how many requests currently hold a global token.
func (s *Server) globalInFlight() int {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	return s.globalHeld
}

// modelInFlight reports how many requests currently hold a bucket token for
// model, keyed by the normalized name the bucket is created under.
func (s *Server) modelInFlight(model string) int {
	s.slotsMu.Lock()
	defer s.slotsMu.Unlock()
	return s.modelHeld[gates.NormalizeModelName(model)]
}

func (s *Server) forward(w http.ResponseWriter, r *http.Request, caller string, release func(), abort *leaseAbort, model string, requestID string, queueWaitMillis int) {
	started := time.Now()
	// queuedMillis accumulates every admission wait this request endured: the
	// first admission before the forward, and any re-admission a retry fired
	// under the gates. The record states the whole wait, never one slice of it.
	queuedMillis := queueWaitMillis
	// The recorder starts at 0 — nothing written yet. Every answered path
	// writes a status through WriteHeader before this defer runs; the
	// client-exit paths return unwritten, and the record reads an unwritten
	// recorder as "answered no status" rather than inventing an answered 200.
	recorder := &telemetry.StatusRecorder{ResponseWriter: w}

	var capture *telemetry.Capture
	// Capture exists only for a real usage log: the no-op that stands in for an
	// unset Config.Usage enables no capture, so telemetry off captures nothing
	// exactly as before. The decisions surface reads its own usage shape
	// (input_tokens/output_tokens/input_tokens_details) through a
	// decisions-surface capture; every other surface keeps the chat-shape
	// capture and its accounting untouched.
	if s.usageEnabled {
		if r.URL.Path == decisionsPath {
			capture = telemetry.NewDecisionsCapture(0)
		} else {
			capture = telemetry.NewCapture(0)
		}
	}
	// An images answer carries its images inline, so the count comes from a
	// bounded scan of the stream instead of from the tail kept for tokens.
	var images *telemetry.ImageCount
	if capture != nil && isImagePath(r.URL.Path) {
		images = telemetry.NewImageCount()
	}
	upstreamFailed := false
	// upstreamFailure classifies the transport-level cause of a failed
	// upstream call for the record: the closed set timeout/connect/reset/eof/
	// other, set on every dead attempt and written only on the records the
	// relay answers with its own 502 because the upstream never answered — a
	// retried-and-succeeded request stays unmarked, exactly like upstream_error.
	upstreamFailure := ""
	streamInterrupted := false
	// responseInvalidUTF8 marks the record when the bytes the caller received
	// carried invalid UTF-8 (T2, advisory R3-002): set once the stream ends,
	// read by the record's defer. A valid body — including a multi-byte
	// character split across reads — never sets it, and bytes a failed write
	// never delivered never set it either.
	responseInvalidUTF8 := false
	retriesFired := 0
	// The retry path takes the slot over: each attempt releases it before its
	// wait and re-acquires it under the gates before the next attempt, and this
	// defer returns the last one. ServeHTTP's own defer releases the original
	// (idempotent), so the chain is returned exactly once.
	currentRelease := release
	tookOver := false
	defer func() {
		if tookOver {
			currentRelease()
		}
	}()
	defer func() {
		if capture == nil {
			return
		}
		prompt, completion, seen := capture.Usage()
		// The model the relay knows: what the outbound capture read from the
		// request body when the body was read, else the admission-time peek
		// that chose the model's slot. A dial or transport failure can leave
		// the body unread, and the record must not lose a model the relay
		// already knew — while a request that named none stays unnamed.
		recordModel := capture.Model()
		if recordModel == "" {
			recordModel = model
		}
		// The status the relay answered with. The client-exit paths answer
		// nothing — the recorder never saw a WriteHeader — so the record
		// carries no status at all rather than a phantom 200: absent means
		// absent, never invented (usage/v1 null semantics, provider-contract §5).
		var answered *int
		if recorder.Status != 0 {
			status := recorder.Status
			answered = &status
		}
		record := telemetry.Record{
			Timestamp:           started.UTC(),
			Path:                r.URL.Path,
			RequestID:           requestID,
			Status:              answered,
			QueueWaitMillis:     queuedMillis,
			DurationMillis:      time.Since(started).Milliseconds(),
			Model:               recordModel,
			PromptTokens:        prompt,
			CompletionTokens:    completion,
			CachedTokens:        capture.CachedTokens(),
			ReasoningTokens:     capture.ReasoningTokens(),
			UsageSeen:           seen,
			UpstreamError:       upstreamFailed,
			Retries:             retriesFired,
			Caller:              caller,
			StreamInterrupted:   streamInterrupted,
			ResponseInvalidUTF8: responseInvalidUTF8,
		}
		if images != nil {
			record.Images = images.Count()
		}
		if upstreamFailed && upstreamFailure != "" {
			record.UpstreamFailure = upstreamFailure
		}
		s.writeUsage(record,
			failureField{"request_id", requestID},
			failureField{"model", recordModel},
			failureField{"caller", caller},
			failureField{"path", r.URL.Path},
		)
	}()

	// The in-flight request is tied to its lease generation (S3): a TTL reclaim
	// of the generation fires the abort handle and cancels this context, so the
	// upstream request ends with the lease instead of running on until an
	// independent timeout fires. The tie is the generation's own handle, so a
	// reclaimed generation can never cancel a later lease that reused the slot.
	// The independent bounds below — the request-timeout deadline and the stream
	// idle watchdog — derive from this context and stay exactly as they were.
	abortCtx, cancelAbort := context.WithCancel(r.Context())
	defer cancelAbort()
	if abort != nil {
		abort.set(cancelAbort)
	}

	ctx := abortCtx
	if s.requestTimeout > 0 {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, s.requestTimeout)
		defer cancel()
	}
	// The stream idle bound aborts a negotiated SSE stream that produces no
	// byte for longer than the bound: a derived per-request context carries
	// the abort, and the watchdog cancels it when the stream goes idle. Zero
	// (the relay's own default) disables it and derives nothing.
	var cancelStreamIdle context.CancelFunc
	// idleAborted reports the idle bound fired on this request's stream: an
	// abort it causes classifies as timeout, not as a wire fault.
	var idleAborted atomic.Bool
	if s.streamIdleTimeout > 0 {
		ctx, cancelStreamIdle = context.WithCancel(ctx)
		defer cancelStreamIdle()
	}

	target := *s.upstream
	target.Path = joinPath(s.upstream.Path, upstreamPath(r.URL.Path))
	target.RawQuery = r.URL.RawQuery

	// The idempotency gate (ODD jai-inference-audit-2026-12-20 S3): the retry
	// path opens only for a request that carries a syntactically valid
	// Idempotency-Key header — present, non-empty, at most 255 bytes, every
	// byte visible ASCII (0x21..0x7E, so no CR/LF, no control characters, no
	// space). The header itself travels upstream unchanged with the caller's
	// own headers; the relay verifies presence and format, never the
	// upstream's idempotency semantics — the caller supplies that guarantee.
	// A missing or invalid key means a single attempt even on a normally
	// retryable failure; the configured budget still bounds every retry the
	// gate opens.
	retriesAllowed := s.retry.MaxRetries > 0 && validIdempotencyKey(r.Header.Get("Idempotency-Key"))

	// A retry can only resend a body the relay still holds: with the retry
	// path open for this request, the body is buffered up to maxRetryBodyBytes
	// so every attempt gets a fresh reader over the same bytes. A body beyond
	// the bound is forwarded byte for byte but never retried, and a body that
	// was already consumed is never resent from a saved prefix alone. A
	// gate-closed request is single-attempt, so its body is never buffered.
	makeBody := func() io.Reader { return r.Body }
	attempts := 1
	if retriesAllowed {
		if buffered, ok := bufferForRetry(r.Body); ok {
			makeBody = func() io.Reader { return bytes.NewReader(buffered) }
			attempts = 1 + s.retry.MaxRetries
		} else {
			makeBody = func() io.Reader { return bufferedBody(buffered, r.Body) }
		}
	}

	// warnUpstreamFailure emits the one warn line for a relay-authored
	// upstream failure — the transport failure that ended the request and the
	// retry-exhausted upstream status alike: the status the relay answered
	// with, the classified cause (timeout/connect/reset/eof/other, or the
	// exhausted upstream status), the attempt count that ended the request and
	// the correlation fields the usage record already carries. The model is
	// the same fallback the record carries: the capture's read model, else the
	// admission-time peek, and a request that named none stays unnamed.
	warnUpstreamFailure := func(answeredStatus int, cause string, attempts int) {
		s.warnFailure("upstream failure",
			failureField{"request_id", requestID},
			failureField{"model", failureModelFor(capture, model)},
			failureField{"caller", caller},
			failureField{"path", r.URL.Path},
			failureField{"status", strconv.Itoa(answeredStatus)},
			failureField{"cause", cause},
			failureField{"attempts", strconv.Itoa(attempts)},
			failureField{"duration_ms", strconv.FormatInt(time.Since(started).Milliseconds(), 10)},
		)
	}

	var response *http.Response
	for attempt := 1; ; attempt++ {
		var body io.Reader = makeBody()
		if capture != nil {
			body = capture.RequestBody(body)
		}

		outbound, err := http.NewRequestWithContext(ctx, r.Method, target.String(), body)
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

		var doErr error
		response, doErr = s.client.Do(outbound)
		if doErr != nil {
			if ctx.Err() != nil {
				// The request's context ended it: the caller left, the relay's own
				// bound fired, or this lease's TTL was reclaimed and cancelled the
				// in-flight request. The slot is already returned — by the reclaim
				// or by the deferred release — so nothing else is owed here.
				return
			}
			s.Metrics.UpstreamTransportFailures.Add(1)
			upstreamFailure = classifyTransportFailure(doErr)
			// A transport failure is retried exactly like a retryable status —
			// but never when the error is the relay's own response-header
			// deadline: another attempt would triple the caller's wait on an
			// upstream that only needs time, so that stays single-attempt.
			if attempt < attempts && !isResponseHeaderDeadline(doErr) {
				// The attempt's slot is released before the wait: a retry must not
				// hold concurrency capacity while it waits for the upstream. The
				// wait is the same capped backoff the status path waits when the
				// upstream stated no Retry-After — a dead upstream stated none.
				currentRelease()
				tookOver = true
				retriesFired++
				s.Metrics.UpstreamRetries.Add(1)
				decision := s.retryAttempt(ctx, model, backoffDelay(attempt))
				if !decision.proceed {
					if decision.boundFull {
						// The bound was full at re-acquire time: the retry does not
						// sneak past the gate. The record carries the whole queue
						// wait, the expired re-admission slice included.
						queuedMillis += decision.queueWaitMillis
						upstreamFailed = true
						s.Metrics.RetryExhausted.Add(1)
						writeTransportFailureError(recorder, attempt, "the retry could not be re-acquired under the gates")
						warnUpstreamFailure(http.StatusBadGateway, upstreamFailure, attempt)
						return
					}
					return // the caller left; the slot is already released by defer
				}
				currentRelease = decision.release
				// Re-tie the abort to the re-acquired generation: the request now
				// holds that lease, so its TTL reclaim is what cancels the next
				// attempt. The released generation's handle is abandoned with its
				// stopped timer, so it can never reach this request.
				decision.abort.set(cancelAbort)
				queuedMillis += decision.queueWaitMillis
				continue
			}
			upstreamFailed = true
			if s.retry.MaxRetries > 0 && !isResponseHeaderDeadline(doErr) {
				// The retry path was configured and the request ends
				// single-attempt: the budget is spent, the body could not be
				// re-wrapped, or the idempotency gate never opened the path
				// (no valid Idempotency-Key). The relay answers its own
				// classified error, never the raw failure.
				s.Metrics.RetryExhausted.Add(1)
			}
			writeTransportFailureError(recorder, attempt, "")
			warnUpstreamFailure(http.StatusBadGateway, upstreamFailure, attempt)
			return
		}

		// A response the upstream actually answered lands here whatever its
		// status: a 429 or 5xx is upstream distress the transport counter
		// cannot see, so it is counted here, once per attempt, before the
		// retry decision. Terminal statuses fall through uncounted.
		if retryableStatus(response.StatusCode) {
			s.Metrics.UpstreamErrorResponses.Add(1)
		}

		// One retry budget per client request: the status decides, the hop never
		// multiplies it, and the budget guard was debited once upstream of here.
		if attempt < attempts && retryableStatus(response.StatusCode) {
			wait := retryDelay(response, attempt, s.retry.RetryAfterCap)
			drainBounded(response.Body, maxDrainBytes)
			response.Body.Close()
			// The attempt's slot is released before the wait: a retry must not
			// hold concurrency capacity while it waits for the upstream.
			currentRelease()
			tookOver = true
			retriesFired++
			s.Metrics.UpstreamRetries.Add(1)
			decision := s.retryAttempt(ctx, model, wait)
			if !decision.proceed {
				if decision.boundFull {
					// The bound was full at re-acquire time (another request holds
					// it): the retry does not sneak past the gate, and the record
					// carries the whole queue wait — the initial admission wait
					// plus the re-admission slice that expired.
					queuedMillis += decision.queueWaitMillis
					upstreamFailed = true
					s.Metrics.RetryExhausted.Add(1)
					writeUpstreamFailureError(recorder, response.StatusCode, attempt, "the retry could not be re-acquired under the gates")
					warnUpstreamFailure(relayAnsweredStatus(response.StatusCode), strconv.Itoa(response.StatusCode), attempt)
					return
				}
				return // the caller left during the wait or the re-acquire
			}
			currentRelease = decision.release
			// Re-tie the abort to the re-acquired generation, exactly as the
			// transport-failure path does: the next attempt runs under the new
			// lease, so the new lease's reclaim is what cancels it.
			decision.abort.set(cancelAbort)
			queuedMillis += decision.queueWaitMillis
			continue
		}
		if s.retry.MaxRetries > 0 && retryableStatus(response.StatusCode) {
			// The retry path was configured but this request ends
			// single-attempt: either the budget is spent, the body could not
			// be re-wrapped, or the idempotency gate never opened the path
			// (no valid Idempotency-Key). The relay answers with its own
			// classified error, never the raw upstream body.
			reason := "the retry budget is spent"
			if !retriesAllowed {
				reason = "the request carries no valid Idempotency-Key"
			}
			drainBounded(response.Body, maxDrainBytes)
			response.Body.Close()
			upstreamFailed = true
			s.Metrics.RetryExhausted.Add(1)
			writeUpstreamFailureError(recorder, response.StatusCode, attempt, reason)
			warnUpstreamFailure(relayAnsweredStatus(response.StatusCode), strconv.Itoa(response.StatusCode), attempt)
			return
		}
		break
	}
	defer response.Body.Close()

	copyResponseHeaders(recorder.Header(), response.Header)
	// The relay's own correlation id wins over any X-Request-Id the upstream
	// echoed or the caller's headers carried: one request, one id — the one the
	// record carries. Set replaces every value the copy may have added.
	recorder.Header().Set("X-Request-Id", requestID)
	recorder.WriteHeader(response.StatusCode)

	// Every error status the upstream answered with marks the record (T15):
	// a forwarded 520 — or any other status >= 400 this relay did not generate —
	// is upstream distress the usage log must classify without guesswork, the
	// same fact the exhausted and stream-interrupted paths already carry. Local
	// refusals never travel this path: they carry their own `rejected` field and
	// are answered before any upstream call, and 2xx records stay unmarked.
	if response.StatusCode >= 400 {
		upstreamFailed = true
	}

	var responseBody io.Reader = response.Body
	if capture != nil {
		responseBody = capture.ResponseBody(response.Body)
	}
	if images != nil {
		responseBody = images.Observe(responseBody)
	}

	// The negotiated SSE answer on the chat completions path: its stream is
	// watched for the terminal completion signal — a clean EOF without one is
	// an interrupted stream — and, when the idle bound is in force, armed with
	// the watchdog that aborts a stream producing no byte for longer than the
	// bound. The bytes travel unchanged either way. Every other body, and
	// every non-2xx answer, is untouched.
	var watch *sseTerminalWatch
	if isNegotiatedSSE(r.URL.Path, response) {
		watch = &sseTerminalWatch{source: responseBody}
		if s.streamIdleTimeout > 0 {
			watch.armIdleWatchdog(ctx, func() {
				idleAborted.Store(true)
				cancelStreamIdle()
			}, s.streamIdleTimeout)
		}
		responseBody = watch
	}

	// The UTF-8 validity validator (T2, advisory R3-002) wraps the last reader
	// of the forwarding chain: it sees exactly the bytes the caller receives —
	// after the capture, the image counter and the SSE terminal watch — and
	// passes them through unchanged. It accounts a chunk only once the
	// caller's write has landed it — stream confirms the written bytes — so a
	// failed or partial write never counts bytes the caller never saw. The
	// bytes on the wire are never rewritten, buffered or delayed; a multi-byte
	// character split across reads never counts: only the partial rune tail
	// carries across reads.
	validator := newUTF8Validator(responseBody)

	clientLeft, interrupted, streamCause := stream(recorder, validator, r.Context(), watch)
	if interrupted {
		// The caller already has the truncated stream; the failure is made
		// visible here instead of being invented as an SSE error frame.
		streamInterrupted = true
		upstreamFailed = true
		s.Metrics.StreamInterrupted.Add(1)
		cause := streamCause
		if idleAborted.Load() {
			// The idle bound fired: the abort is the bound's own, not a wire
			// fault, and it classifies as timeout.
			cause = "timeout"
		}
		s.warnFailure("upstream stream interrupted after headers were sent",
			failureField{"request_id", requestID},
			failureField{"model", failureModelFor(capture, model)},
			failureField{"caller", caller},
			failureField{"path", r.URL.Path},
			failureField{"status", strconv.Itoa(recorder.Status)},
			failureField{"cause", cause},
			failureField{"duration_ms", strconv.FormatInt(time.Since(started).Milliseconds(), 10)},
		)
	}
	if clientLeft {
		// A departure is its own fact: the caller stopped wanting the answer.
		// It is never upstream distress, so it moves its own counter only —
		// and only when the terminal completion signal had not yet been
		// delivered to the caller (advisory R3-001): a signal the read side
		// marked but whose write failed never reached the caller, so the
		// failed write is a real departure. A client that closes after the
		// delivered terminal signal is a clean end, not a departure, and
		// moves no counter and logs nothing.
		if watch == nil || !watch.terminalDelivered() {
			s.Metrics.StreamClientLeft.Add(1)
			s.warnFailure("client departure before the terminal completion signal",
				failureField{"request_id", requestID},
				failureField{"model", failureModelFor(capture, model)},
				failureField{"caller", caller},
				failureField{"path", r.URL.Path},
				failureField{"status", strconv.Itoa(recorder.Status)},
				failureField{"duration_ms", strconv.FormatInt(time.Since(started).Milliseconds(), 10)},
			)
		}
		// Drain a small bounded amount so the connection can return to the
		// keep-alive pool instead of being discarded mid-answer.
		drainBounded(response.Body, maxDrainBytes)
	}

	// The response encoding validity (T2, advisory R3-002): one counter move,
	// one record mark and one warn line per response whose delivered body
	// carried invalid UTF-8 — however many invalid sequences the body held.
	// The line carries the invalid byte count, never the bytes themselves: a
	// valid body — including one whose multi-byte characters straddle chunk
	// boundaries — moves nothing and logs nothing, and bytes a failed write
	// never delivered never move it either.
	if invalidBytes := validator.InvalidBytes(); invalidBytes > 0 {
		responseInvalidUTF8 = true
		s.Metrics.ResponseInvalidUTF8.Add(1)
		s.warnFailure("response body carried invalid UTF-8",
			failureField{"request_id", requestID},
			failureField{"model", failureModelFor(capture, model)},
			failureField{"caller", caller},
			failureField{"path", r.URL.Path},
			failureField{"status", strconv.Itoa(recorder.Status)},
			failureField{"invalid_bytes", strconv.Itoa(invalidBytes)},
			failureField{"duration_ms", strconv.FormatInt(time.Since(started).Milliseconds(), 10)},
		)
	}
}

// stream copies the body out as it arrives. A buffered copy would turn
// server-sent events into one late lump, which is the difference between a
// streaming answer and a stalled one. It reports whether the client left
// before the body ended — at the write boundary, or at a read failure that
// happened after the caller's request context was already cancelled — and
// whether the stream was interrupted: an upstream read that failed for a
// reason other than a clean end of stream, with a live request context, after
// the headers were already sent, or a negotiated SSE stream (watch set) that
// reached a clean EOF without ever carrying its terminal completion signal.
// The cause names the interruption for the warn line: eof for the missing
// terminal signal, else the classified wire error of the failed read.
//
// Every chunk the caller's write accepts is confirmed to the encoding
// validator — only delivered bytes are ever counted (advisory R3-002) — and a
// negotiated stream's terminal watch marks its signal delivered (advisory
// R3-001): a write that fails confirms neither.
//
// The context consulted on the read-failure path is the caller's own request
// context, never the relay's derived timeout context: a request timeout is
// the relay's own deadline, and a read failure under it is still an upstream
// that did not finish, not a departure.
func stream(w http.ResponseWriter, validator *utf8Validator, ctx context.Context, watch *sseTerminalWatch) (clientLeft, interrupted bool, cause string) {
	flusher, _ := w.(http.Flusher)
	buffer := make([]byte, 8*1024)
	for {
		read, readErr := validator.Read(buffer)
		if read > 0 {
			if _, writeErr := w.Write(buffer[:read]); writeErr != nil {
				return true, false, ""
			}
			// The write landed: the validator accounts exactly these bytes —
			// bytes a failed write never carried — and the terminal watch
			// confirms delivery of a terminal signal marked on the read side.
			validator.confirm(buffer[:read])
			if watch != nil {
				watch.markWritten()
			}
			if flusher != nil {
				flusher.Flush()
			}
		}
		if readErr != nil {
			if errors.Is(readErr, io.EOF) {
				// A clean end: a partial rune the delivered bytes left carried is
				// a truncated rune — counted once as the tail it forms. Only a
				// clean end finishes the validator: a failed read or a departure
				// never counts the tail, exactly as before.
				validator.finish()
				// A negotiated SSE stream that reaches a clean EOF without any
				// terminal completion signal is an interrupted stream, not a
				// clean end: the same observable effects as a read failure. Every
				// other body ends clean, exactly as before.
				if watch != nil && !watch.terminal() {
					return false, true, "eof"
				}
				return false, false, ""
			}
			if ctx.Err() != nil {
				// The caller left: the read failure is the cancellation
				// becoming visible on the wire, not an upstream fault.
				return true, false, ""
			}
			return false, true, classifyTransportFailure(readErr)
		}
	}
}

// utf8Validator checks the UTF-8 well-formedness of the response body the
// relay forwards (ODD nan-failure-observability T2, advisory R3-002): it wraps
// the last reader of the forwarding chain, but it accounts only bytes the
// caller's write actually delivered — confirm scans a chunk once the write
// landed — so a failed or partial write never counts bytes the caller never
// saw. It never buffers, never delays and never rewrites a byte — Read
// forwards every byte unchanged. A multi-byte character split across two
// delivered chunks never counts: at most the partial rune tail (at most three
// bytes) carries across confirms, and a tail still incomplete at a clean EOF
// is a truncated rune — finish counts its bytes as invalid. A read failure
// that is not a clean end is the stream's own fact (the interruption line
// already carries it) and never an encoding count.
type utf8Validator struct {
	src io.Reader
	// carry holds the partial rune tail across reads: the bytes of the
	// incomplete sequence seen so far, at most the four bytes of the longest
	// UTF-8 sequence. carryLen is how many of them are present and carryNeed
	// how many the sequence needs in total.
	carry     [4]byte
	carryLen  int
	carryNeed int
	// firstMin/firstMax are the byte range the next continuation byte must
	// fall in: the first continuation byte carries the overlong, surrogate and
	// above-U+10FFFF checks; every later continuation is 0x80..0xBF.
	firstMin, firstMax byte
	// invalidBytes counts the invalid bytes that reached the caller: every
	// byte of a failed sequence (a bad continuation counts the lead and the
	// continuations the sequence had already carried), every invalid lead or
	// stray continuation byte, and the tail of a truncated rune at EOF. Only
	// confirmed-delivered bytes ever enter the count.
	invalidBytes int
}

func newUTF8Validator(src io.Reader) *utf8Validator {
	return &utf8Validator{src: src, firstMin: 0x80, firstMax: 0xBF}
}

// InvalidBytes reports how many invalid bytes the delivered body carried. One
// response counts once however many invalid sequences it holds: the caller
// reads this after the stream ends and moves its own counters.
func (v *utf8Validator) InvalidBytes() int { return v.invalidBytes }

// Read forwards every byte unchanged. The scan happens in confirm, once the
// caller's write has landed the bytes: a byte the write failed never enters
// the count.
func (v *utf8Validator) Read(p []byte) (int, error) {
	return v.src.Read(p)
}

// confirm scans the bytes the caller's write just delivered and counts the
// invalid sequences they carry. The partial-rune tail carries across confirms
// exactly as it carried across reads: a character split between two delivered
// chunks never counts.
func (v *utf8Validator) confirm(chunk []byte) { v.scan(chunk) }

// finish ends the body at a clean EOF: a partial rune still carried is a
// truncated rune — its bytes count as invalid, once as the tail they form.
// Only a clean end finishes the validator: a failed read or a departure never
// counts the tail, exactly as before.
func (v *utf8Validator) finish() {
	if v.carryLen > 0 {
		v.invalidBytes += v.carryLen
		v.carryLen = 0
	}
}

// scan walks the bytes of one read: a carried partial sequence first expects
// its continuation bytes, then every byte starts (or completes) a sequence of
// its own. The bytes are never altered — only counted.
func (v *utf8Validator) scan(chunk []byte) {
	for _, b := range chunk {
		if v.carryLen > 0 {
			if b&0xC0 == 0x80 && b >= v.firstMin && b <= v.firstMax {
				v.carry[v.carryLen] = b
				v.carryLen++
				v.firstMin, v.firstMax = 0x80, 0xBF
				if v.carryLen == v.carryNeed {
					v.carryLen = 0 // the sequence completed: nothing carries on
				}
				continue
			}
			// The continuation is not one: the whole partial sequence is
			// invalid, counted as the bytes it had carried, and this byte
			// starts over as a fresh lead.
			v.invalidBytes += v.carryLen
			v.carryLen = 0
		}
		if b < 0x80 {
			continue // ASCII is always well formed: no sequence to carry
		}
		need, min, max := utf8LeadShape(b)
		if need == 0 {
			v.invalidBytes++ // an invalid lead or a stray continuation byte
			continue
		}
		v.carry[0] = b
		v.carryLen = 1
		v.carryNeed = need
		v.firstMin, v.firstMax = min, max
	}
}

// utf8LeadShape describes the sequence a lead byte starts under RFC 3629:
// need is the sequence length in bytes (0 = the byte is not a valid lead — a
// stray continuation, an overlong C0/C1 lead or a lead above U+10FFFF), and
// min/max the byte range the sequence's first continuation byte must fall in —
// the overlong, surrogate and above-U+10FFFF checks live there.
func utf8LeadShape(b byte) (need int, min, max byte) {
	switch {
	case b >= 0xC2 && b <= 0xDF:
		return 2, 0x80, 0xBF
	case b == 0xE0:
		return 3, 0xA0, 0xBF // E0 A0..BF is overlong
	case b >= 0xE1 && b <= 0xEC:
		return 3, 0x80, 0xBF
	case b == 0xED:
		return 3, 0x80, 0x9F // ED A0..BF is a surrogate, not a code point
	case b >= 0xEE && b <= 0xEF:
		return 3, 0x80, 0xBF
	case b == 0xF0:
		return 4, 0x90, 0xBF // F0 80..8F is overlong
	case b >= 0xF1 && b <= 0xF3:
		return 4, 0x80, 0xBF
	case b == 0xF4:
		return 4, 0x80, 0x8F // F4 90.. is above U+10FFFF
	default:
		return 0, 0, 0
	}
}

// failureField is one correlation field of a failure warn line, rendered as
// key=value: a field whose value is empty does not apply to this failure and
// is omitted rather than rendered as a phantom.
type failureField struct {
	key   string
	value string
}

// warnFailure emits one relay failure line in the structured key=value shape
// providers/nan/README.md documents: the event names the failure, and every
// field after it is a correlation field that applies to this failure
// (request_id, model, caller, path, status, cause, attempts, duration_ms).
// The line never carries bodies, headers or credentials: caller is the
// fingerprint/ip form the usage record already carries, and the rest are the
// relay's own facts about the request. Every field value travels escaped:
// a byte outside the failure token set is percent-encoded, so a
// client-controlled value — the model read from the request body, the request
// path — can never emit a raw whitespace or control byte, split the line or
// forge a token. One failure stays exactly one line.
func (s *Server) warnFailure(event string, fields ...failureField) {
	var line strings.Builder
	line.WriteString("nan-proxy: ")
	line.WriteString(event)
	for _, field := range fields {
		if field.value == "" {
			continue
		}
		line.WriteString(" ")
		line.WriteString(field.key)
		line.WriteString("=")
		writeFailureToken(&line, field.value)
	}
	s.warn("%s", line.String())
}

// failureTokenSafeByte reports whether b travels a failure-line value
// byte-identical: the token set the documented line shapes use — letters,
// digits and -_.:/, which covers a model name, a served path and the
// fingerprint/ip caller form. Every other byte — whitespace, C0/C1 control
// characters, DEL, '=', a quote — is percent-encoded, so no client-controlled
// value can split the line, forge a token or color a terminal.
func failureTokenSafeByte(b byte) bool {
	switch {
	case b >= 'a' && b <= 'z', b >= 'A' && b <= 'Z', b >= '0' && b <= '9',
		b == '-', b == '_', b == '.', b == ':', b == '/':
		return true
	}
	return false
}

// writeFailureToken appends value to the failure line, percent-encoding every
// byte outside the failure token set as %XX.
func writeFailureToken(line *strings.Builder, value string) {
	const hexDigits = "0123456789ABCDEF"
	for i := 0; i < len(value); i++ {
		b := value[i]
		if failureTokenSafeByte(b) {
			line.WriteByte(b)
			continue
		}
		line.WriteByte('%')
		line.WriteByte(hexDigits[b>>4])
		line.WriteByte(hexDigits[b&0x0F])
	}
}

// failureModelFor names the model a failure warn line carries: what the
// outbound capture read from the request body when it read one, else the
// admission-time peek that chose the model's slot — the same fallback the
// usage record carries. A request that named none stays unnamed and the line
// omits the field.
func failureModelFor(capture *telemetry.Capture, model string) string {
	if capture != nil {
		if captured := capture.Model(); captured != "" {
			return captured
		}
	}
	return model
}

// relayAnsweredStatus is the ONE place the status the relay's own classified
// error answers with is decided for an exhausted retryable upstream status: a
// 429 cause keeps the rate-limit shape, any other retryable cause is a 502.
// writeUpstreamFailureError derives the status and the error code it writes
// from this helper, and the warn line reads it from the same helper, so a
// future policy change cannot mislabel one without the other (advisory
// R2-duplicated-answered-status-policy).
func relayAnsweredStatus(upstreamStatus int) int {
	if upstreamStatus == http.StatusTooManyRequests {
		return http.StatusTooManyRequests
	}
	return http.StatusBadGateway
}

// Sweep evicts idle caller buckets, bounding the relay's own memory.
func (s *Server) Sweep(maxIdle time.Duration) { s.perCaller.Load().Sweep(maxIdle) }

// Callers reports how many caller buckets are held, for metrics.
func (s *Server) Callers() int { return s.perCaller.Load().Keys() }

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

// upstreamPath resolves the path to request from the upstream for a served
// client path. Every other served path is forwarded exactly as the caller
// sent it. /v2/rerank is the documented alias of /v1/rerank, and this plumbing
// can only compose paths under the upstream base, which already ends in /v1:
// forwarding /v2/rerank literally would request /v1/v2/rerank, a path no
// provider serves. So /v2/rerank is forwarded to the base-relative rerank
// path (/v1/rerank on the standard base), the same endpoint the alias names.
// Nothing else is rewritten.
func upstreamPath(path string) string {
	if path == "/v2/rerank" {
		return "/v1/rerank"
	}
	return path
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
	mediaType, _, err := mime.ParseMediaType(contentType)
	if err != nil {
		return 1
	}
	switch mediaType {
	case "application/json":
		return jsonCount(body)
	case "multipart/form-data":
		match := formImageCountPattern.FindSubmatch(body)
		if match == nil {
			return 1
		}
		count, err := strconv.Atoi(string(match[1]))
		if err != nil || count < 1 {
			return 1
		}
		return count
	default:
		return 1
	}
}

// jsonCount reads the declared count from a JSON body, taking the first
// `"n"` that sits OUTSIDE a string value: a prompt is the caller's own words,
// and a literal "n":9 inside it must not be charged to the month. In valid
// JSON an in-string occurrence is always escaped (\"n\") and the count
// pattern cannot match it anyway; the string-aware scan is the guard for
// lenient bodies that carry the quotes unescaped.
func jsonCount(body []byte) int {
	for _, match := range jsonImageCountPattern.FindAllSubmatchIndex(body, -1) {
		if insideJSONString(body, match[0]) {
			continue
		}
		count, err := strconv.Atoi(string(body[match[2]:match[3]]))
		if err != nil || count < 1 {
			return 1
		}
		return count
	}
	return 1
}

// insideJSONString reports whether offset falls inside a JSON string value,
// honouring backslash escapes. It is one bounded walk over the peeked prefix:
// the walk stops at offset, so the cost stays inside the peek window.
func insideJSONString(body []byte, offset int) bool {
	inString := false
	escaped := false
	for i := 0; i < offset && i < len(body); i++ {
		c := body[i]
		switch {
		case escaped:
			escaped = false
		case inString && c == '\\':
			escaped = true
		case c == '"':
			inString = !inString
		}
	}
	return inString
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

// meteringKey identifies a caller for the per-minute bucket. The provider
// meters 60 requests per minute per API key, so the bucket is keyed on the
// caller's credential: a short SHA-256 fingerprint of the Authorization
// header value, which is not reversible to the credential and never appears
// in state, logs or telemetry beyond this fingerprint. Without an
// Authorization header the caller's address is the only identity available,
// and the bucket falls back to it so nothing that works today breaks.
func meteringKey(r *http.Request) string {
	if auth := r.Header.Get("Authorization"); auth != "" {
		sum := sha256.Sum256([]byte(auth))
		return "cred:" + hex.EncodeToString(sum[:8])
	}
	return "ip:" + callerKey(r)
}

// hopByHopHeaders are the headers RFC 9110 forbids forwarding between hops:
// they describe one single transport-level connection, so copying them to the
// caller (or upstream) would speak for a connection the relay does not own.
var hopByHopHeaders = []string{
	"Connection", "Keep-Alive", "Transfer-Encoding", "Proxy-Authenticate",
	"Proxy-Authorization", "Te", "Trailer", "Upgrade",
}

// copyResponseHeaders copies the upstream's response headers to the caller,
// minus the hop-by-hop set and whatever names the Connection header lists.
func copyResponseHeaders(dst, src http.Header) {
	listed := map[string]bool{}
	for _, value := range src["Connection"] {
		for _, name := range strings.Split(value, ",") {
			if trimmed := strings.TrimSpace(name); trimmed != "" {
				listed[http.CanonicalHeaderKey(trimmed)] = true
			}
		}
	}
	for name, values := range src {
		canonical := http.CanonicalHeaderKey(name)
		if slices.Contains(hopByHopHeaders, canonical) || listed[canonical] {
			continue
		}
		for _, value := range values {
			dst.Add(name, value)
		}
	}
}

// drainBounded reads at most limit bytes and discards them, so a connection
// with a mostly-read body can return to the keep-alive pool.
func drainBounded(r io.Reader, limit int64) {
	if r == nil {
		return
	}
	_, _ = io.CopyN(io.Discard, r, limit)
}

// validIdempotencyKey is the deterministic validity rule the retry gate
// applies to the inbound Idempotency-Key header (ODD
// jai-inference-audit-2026-12-20 S3): present, non-empty, at most 255 bytes,
// and every byte visible ASCII (0x21..0x7E) — which excludes CR/LF, every
// control character, the space, and every non-ASCII byte. Over the allowed
// set the byte count is the character count. The relay checks only the
// header's presence and format, never the upstream's idempotency semantics:
// the caller supplies the guarantee that the key identifies one operation.
func validIdempotencyKey(value string) bool {
	if len(value) == 0 || len(value) > 255 {
		return false
	}
	for i := 0; i < len(value); i++ {
		if value[i] < 0x21 || value[i] > 0x7E {
			return false
		}
	}
	return true
}

// retryableStatus is the whole retry rule: 429 and the 5xx range except 501
// and 505 — the two 5xx that name a permanent defect (the server does not
// implement the request, or does not speak the request's HTTP version), which
// no amount of retrying would change — and never a 4xx client-side status such
// as 400, 401, 402, 403 or 404.
func retryableStatus(status int) bool {
	if status == http.StatusTooManyRequests {
		return true
	}
	return status >= 500 && status <= 599 &&
		status != http.StatusNotImplemented &&
		status != http.StatusHTTPVersionNotSupported
}

// retryDelay decides how long to wait before the next attempt: an upstream
// Retry-After header, in seconds or as an HTTP-date, honoured and capped at
// cap; when the header is absent or unreadable, a capped exponential backoff
// with full jitter, so a retry storm cannot synchronise on the same instant.
func retryDelay(response *http.Response, attempt int, cap time.Duration) time.Duration {
	if header := response.Header.Get("Retry-After"); header != "" {
		header = strings.TrimSpace(header)
		if seconds, err := strconv.Atoi(header); err == nil {
			if seconds < 0 {
				seconds = 0
			}
			return min(time.Duration(seconds)*time.Second, cap)
		}
		if when, err := http.ParseTime(header); err == nil {
			wait := time.Until(when)
			if wait < 0 {
				wait = 0
			}
			return min(wait, cap)
		}
	}
	return backoffDelay(attempt)
}

// backoffDelay is the capped exponential backoff with full jitter both retry
// paths wait when no Retry-After shapes the wait: the status path honours an
// upstream Retry-After, a transport failure stated none, and both wait the
// same bounded backoff, so a retry storm cannot synchronise on the same
// instant.
func backoffDelay(attempt int) time.Duration {
	backoff := retryBackoffBase * time.Duration(1<<uint(attempt-1))
	if backoff > retryBackoffMax {
		backoff = retryBackoffMax
	}
	return time.Duration(rand.Int64N(int64(backoff)))
}

// retryDecision is what one retry decision's wait-and-re-acquire produced.
type retryDecision struct {
	// proceed reports the next attempt may run: the bounded wait elapsed and
	// a slot was re-acquired under the gates.
	proceed bool
	// release is the re-acquired slot, set when proceed.
	release func()
	// abort is the re-acquired generation's abort handle, set when proceed: the
	// request re-ties its in-flight context to it, so the new generation's TTL
	// reclaim cancels the next attempt.
	abort *leaseAbort
	// queueWaitMillis is the admission wait the re-acquire endured.
	queueWaitMillis int
	// boundFull reports the re-acquire found the bound full: the request ends
	// with the relay's own classified error, written by the caller with its own
	// failure shape.
	boundFull bool
}

// retryAttempt is the wait-and-re-acquire half of one retry decision, shared
// by the status-retry and the transport-failure-retry paths. The caller has
// already released the attempt's slot. The bounded wait runs — a client that
// left during it ends the request — and the next attempt re-acquires its slot
// under the gates through the bounded admission path instead of bypassing
// them, exactly like any other request. A wait that expires at re-acquire
// reports boundFull: the caller answers its own classified error and records
// the whole queue wait, the expired slice included.
func (s *Server) retryAttempt(ctx context.Context, model string, wait time.Duration) retryDecision {
	if wait > 0 {
		timer := time.NewTimer(wait)
		select {
		case <-timer.C:
		case <-ctx.Done():
			timer.Stop()
			return retryDecision{}
		}
	}
	// A retry re-acquires only the concurrency slot: the rate admission was spent
	// once on the request's initial admission and covers its retries too.
	// Passing an empty caller and a nil limiter keeps the shared bounded queue
	// without charging the caller's per-minute budget again.
	result := s.admitSlot(model, "", nil, ctx)
	if result.cancelled {
		return retryDecision{}
	}
	if result.refusal {
		return retryDecision{boundFull: true, queueWaitMillis: result.queueWaitMillis}
	}
	return retryDecision{proceed: true, release: result.release, abort: result.abort, queueWaitMillis: result.queueWaitMillis}
}

// isResponseHeaderDeadline reports whether err is the relay's own
// response-header deadline — http.Transport's ResponseHeaderTimeout firing,
// the "timeout awaiting response headers" error, which wraps
// context.DeadlineExceeded. A failure the retry path must not retry: another
// attempt would triple the caller's wait on an upstream that only needs time.
// The relay never sets a client-level timeout, and a request-timeout failure
// is caught by the caller-left branch, so a deadline error that reaches the
// retry decision is the header wait and nothing else.
func isResponseHeaderDeadline(err error) bool {
	return errors.Is(err, context.DeadlineExceeded)
}

// classifyTransportFailure names the transport-level cause of a failed
// upstream call, as the closed set the usage record carries: timeout, connect,
// reset, eof, other. The relay's own response-header deadline reads as
// timeout and a dead connection as connect, reset or eof, so an operator can
// tell a header deadline from a connection that died.
func classifyTransportFailure(err error) string {
	if err == nil {
		return ""
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return "timeout"
	}
	var netErr net.Error
	if errors.As(err, &netErr) && netErr.Timeout() {
		return "timeout"
	}
	var opErr *net.OpError
	if errors.As(err, &opErr) {
		switch {
		case errors.Is(opErr.Err, syscall.ECONNRESET):
			return "reset"
		case opErr.Op == "dial":
			// A refused, unreachable or unresolvable destination: the connection
			// never existed.
			return "connect"
		}
	}
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		return "eof"
	}
	return "other"
}

// retryAfterHeader renders a Retry-After value: whole seconds, rounded up,
// and only when the wait truly exceeds zero. A rate refusal whose bucket has
// already freed a window slot says nothing rather than promising a
// wait of milliseconds rounded up to a second.
func retryAfterHeader(wait time.Duration) string {
	if wait <= 0 {
		return ""
	}
	seconds := int((wait + time.Second - 1) / time.Second)
	if seconds < 1 {
		seconds = 1
	}
	return strconv.Itoa(seconds)
}

// concurrencyRetryAfter renders the Retry-After a concurrency refusal carries:
// whole seconds, rounded up, at least 1, for the wait window still ahead of the
// caller — the full queueWaitMs of an instant or queue-full refusal, and the
// one-second floor once the wait has expired. Unlike the rate refusal's header
// it is never omitted: every concurrency refusal carries it.
func concurrencyRetryAfter(waitMs int) string {
	seconds := (waitMs + 999) / 1000
	if seconds < 1 {
		seconds = 1
	}
	return strconv.Itoa(seconds)
}

// validRequestIDPattern is the shape an inbound X-Request-Id must have to be
// reused as received: 1..128 characters of [A-Za-z0-9._-]. Empty, longer, or
// carrying any other character is replaced by a generated id.
var validRequestIDPattern = regexp.MustCompile(`^[A-Za-z0-9._-]{1,128}$`)

// requestIDFor resolves the request's correlation id: an inbound X-Request-Id
// that matches the shape is reused as received — it already travels in the
// caller's own headers — and anything else is 16 lowercase hex characters from
// crypto/rand. A generated id never travels upstream: the outbound request
// keeps carrying only the caller's own headers, exactly as before, so the id
// loop in forward never adds it.
func requestIDFor(r *http.Request) string {
	if id := r.Header.Get("X-Request-Id"); validRequestIDPattern.MatchString(id) {
		return id
	}
	var buf [8]byte
	if _, err := cryptorand.Read(buf[:]); err != nil {
		// crypto/rand fails only when the OS entropy source is broken; degrade
		// to a time-derived id so a request is never left without one.
		sum := sha256.Sum256([]byte(strconv.FormatInt(time.Now().UnixNano(), 10)))
		return hex.EncodeToString(sum[:8])
	}
	return hex.EncodeToString(buf[:])
}

// waitedMillis renders how long a request waited in the admission queue for
// the usage record: positive whenever it waited, because queue_wait_ms is a
// positive integer when present — a wait shorter than a millisecond is
// recorded as 1 rather than dropped into the omission rule, which covers only
// requests that never waited.
func waitedMillis(since time.Time) int {
	waited := time.Since(since).Milliseconds()
	if waited < 1 {
		waited = 1
	}
	return int(waited)
}

// bufferForRetry reads at most maxRetryBodyBytes of the body and reports
// whether the whole of it fit: only a body held in full can be re-wrapped for
// a second attempt. A body that does not fit (or whose read fails partway)
// comes back as the bytes read so far, and the caller re-wraps them with the
// remainder: the request is then single-attempt but still byte for byte.
func bufferForRetry(body io.Reader) ([]byte, bool) {
	if body == nil {
		return nil, false
	}
	const chunk = 32 * 1024
	buffered := make([]byte, 0, chunk)
	for len(buffered) <= maxRetryBodyBytes {
		tmp := make([]byte, chunk)
		read, err := body.Read(tmp)
		if read > 0 {
			buffered = append(buffered, tmp[:read]...)
		}
		if err != nil {
			if errors.Is(err, io.EOF) && len(buffered) <= maxRetryBodyBytes {
				return buffered, true
			}
			return buffered, false
		}
	}
	return buffered, false
}

// bufferedBody re-wraps a partially buffered body with its remainder, so the
// upstream still receives every byte byte for byte.
func bufferedBody(prefix []byte, body io.Reader) io.Reader {
	return io.MultiReader(bytes.NewReader(prefix), body)
}

// peekModel reads at most modelPeekBytes of the body to learn which model the
// request names, and returns a reader that still yields every byte: the same
// bounded-peek-and-rewrap contract the image budget uses, so per-model slot
// selection never costs a second full body read.
func peekModel(r *http.Request) (string, io.ReadCloser) {
	limit := int64(modelPeekBytes)
	if r.ContentLength >= 0 && r.ContentLength < limit {
		limit = r.ContentLength
	}
	prefix := make([]byte, limit)
	read, _ := io.ReadFull(r.Body, prefix)
	prefix = prefix[:read]
	return telemetry.ModelFromPrefix(prefix), &readerCloser{Reader: io.MultiReader(bytes.NewReader(prefix), r.Body), Closer: r.Body}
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

// writeUpstreamFailureError answers the relay's own classified error when the
// retry path ended without a successful attempt: the OpenAI-shaped error names
// the upstream status that caused it and the attempt count, never the raw
// upstream body. The status it answers with and the code it names derive from
// relayAnsweredStatus — the one classification the warn line reads too, so the
// two can never drift: a 429 cause keeps the rate-limit shape (429,
// upstream_rate_limit); any other retryable cause is the 502 server error
// (upstream_error).
func writeUpstreamFailureError(w http.ResponseWriter, upstreamStatus int, attempts int, reason string) {
	status := relayAnsweredStatus(upstreamStatus)
	code := "upstream_error"
	if status == http.StatusTooManyRequests {
		code = "upstream_rate_limit"
	}
	message := fmt.Sprintf("the upstream answered %d after %s; %s", upstreamStatus, attemptsPhrase(attempts), reason)
	writeOpenAIError(w, status, code, message)
}

// writeTransportFailureError answers the relay's own classified error when the
// upstream never answered at all — every attempt failed at the transport
// level: a 502 upstream_unavailable whose message keeps today's exact
// single-attempt wording for one attempt and names the attempt count once the
// retry path fired. The reason, when present, names why the retry path ended
// (the bound full at re-acquire time).
func writeTransportFailureError(w http.ResponseWriter, attempts int, reason string) {
	message := "the upstream provider did not answer"
	if attempts > 1 {
		message = fmt.Sprintf("the upstream provider did not answer after %s", attemptsPhrase(attempts))
	}
	if reason != "" {
		message += "; " + reason
	}
	writeOpenAIError(w, http.StatusBadGateway, "upstream_unavailable", message)
}

// attemptsPhrase renders the attempt count of an exhaustion message.
func attemptsPhrase(n int) string {
	if n == 1 {
		return "1 attempt"
	}
	return fmt.Sprintf("%d attempts", n)
}

// writeOpenAIError answers in the shape an OpenAI client already parses, so a
// throttled caller sees a first-class error instead of a bare status. The type
// follows the status: a rate refusal is a rate_limit_error, any other 4xx is
// an invalid_request_error, and a 5xx is a server_error. The code keeps
// naming the exact limit or failure, so consumers that branch on code are
// unaffected by the type mapping.
func writeOpenAIError(w http.ResponseWriter, status int, code, message string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"error": map[string]any{"message": message, "type": errorType(status), "code": code},
	})
}

func errorType(status int) string {
	switch {
	case status == http.StatusTooManyRequests:
		return "rate_limit_error"
	case status >= 400 && status < 500:
		return "invalid_request_error"
	default:
		return "server_error"
	}
}
