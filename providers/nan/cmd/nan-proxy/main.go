// Command nan-proxy serves the nan provider through the limits its gate
// declares. It reads the artifact the platform renders from its manifest and
// refuses to start without an enforcing gate: this process is only useful as a
// meter, so serving unmetered traffic would be a silent lie.
//
// The gate's numbers are the ones in force. One thing can change them: the
// optional --limits file, which carries the same object a gate's "limits" field
// carries and is validated by the same rules. It exists because the artifact is
// rendered by a repository this one does not edit: an operator who needs the
// relay metered before that render lands states the numbers here, visibly, and
// without touching the platform. Absent, the file changes nothing at all.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"hash/fnv"
	"io"
	"log"
	"math"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/metricsstate"
	"github.com/Javi3Code/nan-proxy/internal/relay"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

const (
	defaultListen   = "127.0.0.1:8083"
	defaultProvider = "nan"
	// defaultSweepInterval and defaultSweepMaxIdle are the historical sweep
	// literals; NAN_PROXY_SWEEP_INTERVAL and NAN_PROXY_SWEEP_MAX_IDLE
	// configure them (S4/T4 config drift). The defaults keep an unconfigured
	// relay byte-identical.
	defaultSweepInterval = 10 * time.Minute
	defaultSweepMaxIdle  = time.Hour
	// defaultCaptureLimit is the historical telemetry capture bound (16 KiB);
	// NAN_PROXY_CAPTURE_LIMIT configures it.
	defaultCaptureLimit = 16 * 1024
	// defaultRetryBudget is the stated default of NAN_PROXY_RETRIES: retries
	// are disabled by default (audit-consolidation-4 D2). Enabling them is an
	// explicit operational decision — a blind retry of a request the provider
	// may have partially executed can duplicate its generation on a metered
	// provider — and the idempotency gate stays the only path to retries when
	// enabled.
	defaultRetryBudget = 0
	// allowNonLoopbackEnv is the explicit opt-in that admits a non-loopback
	// --listen, named in the codebase's NAN_PROXY_* style and mirroring omlx's
	// OMLX_ALLOW_INSECURE_BASE_URL: off by default, only an explicit
	// affirmative value counts, and an unreadable value is refused, never
	// silently honoured.
	allowNonLoopbackEnv = "NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN"
	// sweepIntervalEnv and sweepMaxIdleEnv configure the idle-caller sweep;
	// captureLimitEnv bounds the telemetry capture. A value that is set but
	// unreadable or non-positive stops the process (audit #8 discipline).
	sweepIntervalEnv = "NAN_PROXY_SWEEP_INTERVAL"
	sweepMaxIdleEnv  = "NAN_PROXY_SWEEP_MAX_IDLE"
	captureLimitEnv  = "NAN_PROXY_CAPTURE_LIMIT"
	usageLogMaxEnv   = "NAN_PROXY_USAGE_LOG_MAX_BYTES"
	// streamIdleEnv bounds a negotiated SSE stream that produces no byte:
	// unset takes the stated default, 0 and the off family disable it, and a
	// value that is set but unreadable or negative stops the process naming the
	// variable (audit #8 discipline).
	streamIdleEnv = "NAN_PROXY_STREAM_IDLE_TIMEOUT"
	// The loop-guard family (T3, S2/S3/S4/S6): NAN_LOOP_GUARD_* configures the
	// optional loop detector. Disabled by default — an unconfigured relay is
	// byte-identical to a build without it. A value that is set but invalid
	// stops the process with a message naming the variable, never a silent
	// fallback (audit #8 discipline).
	loopGuardEnabledEnv      = "NAN_LOOP_GUARD_ENABLED"
	loopGuardProviderEnv     = "NAN_LOOP_GUARD_PROVIDER"
	loopGuardInjectPromptEnv = "NAN_LOOP_GUARD_INJECT_PROMPT"
	// loopGuardRequireSignatureEnv is the opt-in declared-signature policy
	// (ODD local-inference-decisions T3b, S3): when set, an unsigned request
	// stays unknown instead of signing with the request line, so ordinary
	// unsigned traffic cannot false-repeat into inject/stop.
	loopGuardRequireSignatureEnv = "NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE"
	loopGuardRepeatEnv           = "NAN_LOOP_GUARD_REPEAT_SIGNATURE"
	loopGuardRepeatThreshEnv     = "NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD"
	loopGuardRepeatStopEnv       = "NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER"
	loopGuardBurnEnv             = "NAN_LOOP_GUARD_BURN_RATE"
	loopGuardBurnWindowEnv       = "NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS"
	loopGuardBurnMaxEnv          = "NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN"
	loopGuardBurnStopEnv         = "NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER"
	loopGuardNoProgressEnv       = "NAN_LOOP_GUARD_NO_PROGRESS"
	loopGuardNoProgTurnEnv       = "NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN"
	loopGuardNoProgToolEnv       = "NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN"
	loopGuardNoProgStopEnv       = "NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER"
	// The cycle detector family (ODD loop-guard-adapter T3, S2/S3):
	// NAN_LOOP_GUARD_CYCLE selects the additive cycle detector — A-B-A-B and
	// longer cycles over the signature history — and its parameters default to
	// the crate's values (min_repetitions 2, max_period 4, stop_after unset).
	loopGuardCycleEnv          = "NAN_LOOP_GUARD_CYCLE"
	loopGuardCycleMinRepsEnv   = "NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS"
	loopGuardCycleMaxPeriodEnv = "NAN_LOOP_GUARD_CYCLE_MAX_PERIOD"
	loopGuardCycleStopEnv      = "NAN_LOOP_GUARD_CYCLE_STOP_AFTER"
	// metricsStateEnv is the explicit file path the relay's counters are
	// persisted to (T3): unset keeps today's per-process counters, and a value
	// that is set but empty or whitespace stops the process naming the variable
	// — persistence needs a path, and an empty one is a typo, never "off".
	metricsStateEnv = "NAN_PROXY_METRICS_STATE"
	// metricsStateInterval is how often the persistence pump attempts a save:
	// every 5 seconds, but only when a counter changed since the last
	// successful save, so a quiet process writes nothing.
	metricsStateInterval = 5 * time.Second
)

func main() {
	if err := run(os.Args[1:], os.Stdout); err != nil {
		fmt.Fprintf(os.Stderr, "nan-proxy: %v\n", err)
		os.Exit(1)
	}
}

// run is the testable entry point: it builds the service and serves until a
// signal arrives. `listen` is honoured here, which is what lets a test pick a
// loopback port without racing another process.
func run(args []string, stdout io.Writer) error {
	flags := flag.NewFlagSet("nan-proxy", flag.ContinueOnError)
	flags.SetOutput(stdout)
	gatesPath := flags.String("gates", "", "path to the rendered jai-full-agent.gates/v1 artifact (required)")
	limitsPath := flags.String("limits", "", "optional path to a JSON limits object that overrides the gate's numbers (same shape as the gate's \"limits\")")
	listen := flags.String("listen", defaultListen, "loopback address to serve on")
	provider := flags.String("provider", defaultProvider, "upstream provider id to meter")
	upstreamOverride := flags.String("upstream", "", "override the upstream base URL the gate's provider declares")
	if err := flags.Parse(args); err != nil {
		return err
	}
	if *gatesPath == "" {
		return errors.New("--gates is required: the limits come from the platform manifest, never from a default")
	}
	// The listen policy is checked before anything else binds: a routable
	// listen address is an explicit operator decision, never an accident.
	if err := checkListenPolicy(*listen); err != nil {
		return err
	}

	doc, err := gates.Load(*gatesPath)
	if err != nil {
		return err
	}
	// Enforcing is the whole point: a declared-but-not-enforcing gate is
	// reported, never served. The forward target is the gate's own field, never
	// the provider's baseUrl: the platform rewrites that to this proxy.
	gate, err := doc.Enforcing(*provider)
	if err != nil {
		return err
	}
	// The gate's own numbers are reported as they were declared, even when a
	// local override changes them: an operator must be able to see the two
	// apart.
	declared := gate.Limits
	gate, err = withLimitsOverride(gate, *limitsPath)
	if err != nil {
		return err
	}
	upstreamURL := gate.UpstreamBaseURL
	if *upstreamOverride != "" {
		upstreamURL = *upstreamOverride
	}
	target, err := url.Parse(upstreamURL)
	if err != nil || target.Host == "" {
		return fmt.Errorf("upstream %q is not a usable base URL", upstreamURL)
	}

	// A relay that forwards to its own listener meters nothing and loops.
	if sameAddress(*listen, target.Host) {
		return fmt.Errorf("upstream %s is this relay's own listener %s: set the gate's upstreamBaseUrl to the provider", target.Host, *listen)
	}

	// The startup guard (T2): a rate-limit gate with empty limits and no local
	// override would serve unlimited concurrency — slotsMax 0 admits every
	// request — the unmetered traffic this process exists to refuse. The guard
	// is the named rule gates.UnmeteredRefusal, and it is additive: a gate that
	// is not a rate-limit kind starts as before, a gate explicitly disabled
	// (enforced: false) is refused above as "declared but not enforcing" and
	// never by this guard, an explicit --limits override states the numbers and
	// wins, and an explicit maxConcurrent below 1 is refused by name as
	// set-but-invalid, never as empty limits.
	if err := gates.UnmeteredRefusal(gate, *limitsPath != ""); err != nil {
		return err
	}

	// The image budget is resolved before anything binds: an unusable limit or a
	// damaged counter must stop the process, never be papered over with a default
	// nobody chose.
	limits, err := budgetLimits()
	if err != nil {
		return err
	}
	statePath := budgetStatePath()
	if statePath == "" {
		return errors.New("no budget state directory could be resolved: set NAN_PROXY_BUDGET_STATE to a writable file")
	}
	imageBudget, err := budget.Open(statePath, limits)
	if err != nil {
		return fmt.Errorf("image budget: %w", err)
	}

	// Telemetry is opt-in: NAN_PROXY_USAGE_LOG names the JSONL file a separate
	// local tool reads to compute tokens per second and failure rates. Unset
	// (the default) records nothing and changes no behaviour. The off switch
	// (off, 0, false, no — case-insensitive) says "off" explicitly: nothing is
	// recorded and no file is created, while the installer default stays on
	// for everyone who does not set it.
	// The log travels as the relay.UsageLog interface: telemetry off leaves it
	// nil, and relay.New normalizes nil to its no-op UsageLog — capture stays
	// off, nothing is recorded and nothing is counted. The interface is only
	// ever assigned from an opened logger below, so a nil *telemetry.Logger can
	// never reach the config: there is no typed-nil guard to forget here.
	var usageLog relay.UsageLog
	if path := os.Getenv("NAN_PROXY_USAGE_LOG"); path != "" && !usageLogOff(path) {
		maxBytes, err := usageLogMaxBytes()
		if err != nil {
			return err
		}
		logger, err := telemetry.Open(path, maxBytes)
		if err != nil {
			return fmt.Errorf("usage log %q is not writable: %w", path, err)
		}
		defer logger.Close()
		usageLog = logger
	}

	// The sweep and the capture bound are configurable (S4/T4 config drift):
	// the defaults are the historical literals, and a value that is set but
	// unreadable or non-positive stops the process, never a silent fallback.
	sweepInterval, sweepMaxIdle, err := sweepSettings()
	if err != nil {
		return err
	}
	capture, err := captureLimit()
	if err != nil {
		return err
	}
	// The capture bound the relay gets without stating one follows this
	// override; the relay itself is untouched by the configuration.
	telemetry.SetCaptureLimit(capture)

	// The retry path and the two upstream timeouts are configured here: unset
	// takes the retry path's stated default — 0, retries disabled
	// (audit-consolidation-4 D2: enabling retries is an explicit operational
	// decision, because a blind retry can duplicate a generation on a metered
	// provider, and the idempotency gate stays the only path to retries when
	// enabled) — and the relay's stated defaults for the timeouts: the
	// header wait is finite by default (S7/F2: a header-less upstream releases
	// its slot) while the request deadline stays unbounded. A value that is set
	// but unreadable stops the process, like every other stated limit.
	retries, err := nonNegativeEnv("NAN_PROXY_RETRIES", defaultRetryBudget)
	if err != nil {
		return err
	}
	responseHeaderTimeout, err := durationEnv("NAN_PROXY_RESPONSE_HEADER_TIMEOUT")
	if err != nil {
		return err
	}
	requestTimeout, err := durationEnv("NAN_PROXY_REQUEST_TIMEOUT")
	if err != nil {
		return err
	}
	// The stream idle bound bounds a negotiated SSE stream that produces no
	// byte: unset takes the stated default, 0 and the off family disable it,
	// and a value that is set but unreadable or negative stops the process,
	// like every other stated limit.
	streamIdle, err := streamIdleTimeout()
	if err != nil {
		return err
	}

	// The loop guard (T3) is opt-in: disabled by default, the relay behaves
	// byte-identically to a build without it. A set-but-invalid NAN_LOOP_GUARD_*
	// value stops the process here, before anything binds, naming the variable.
	loopGuard, err := loopGuardFromEnv()
	if err != nil {
		return err
	}

	relayConfig := relay.Config{
		Gate:                  gate,
		Upstream:              target,
		Budget:                imageBudget,
		Retry:                 relay.Retry{MaxRetries: retries},
		ResponseHeaderTimeout: responseHeaderTimeout,
		RequestTimeout:        requestTimeout,
		StreamIdleTimeout:     streamIdle,
	}
	// The usage log travels as-is: telemetry off leaves the interface nil and
	// relay.New substitutes its no-op, so this assignment carries no typed-nil
	// guard — only an opened logger can ever have landed in usageLog above.
	relayConfig.Usage = usageLog
	service, err := relay.New(relayConfig)
	if err != nil {
		return err
	}

	// Metrics-state persistence (T3): opt-in via NAN_PROXY_METRICS_STATE. Unset
	// keeps today's per-process counters; a set-but-empty value stops the process
	// naming the variable; an unusable path degrades to per-process counters with
	// one warning, never a crash loop. A valid snapshot seeds the counters so
	// every nan_proxy_*_total line is cumulative across restarts, and its
	// counters_since keeps that instant as the window start.
	metricsStore, metricsSince, err := metricsStateStartup(service, log.Printf)
	if err != nil {
		return err
	}

	mux := serveMux(service, operatorContext{gate: gate, budget: limits, loopGuard: loopGuard, countersSince: metricsSince})
	reloader := &limitsReloader{
		gatesPath:  *gatesPath,
		limitsPath: *limitsPath,
		provider:   *provider,
		declared:   declared,
		service:    service,
		out:        stdout,
	}

	// State the configuration before binding: an operator reading a failed start
	// needs to know which gate and which numbers were in force.
	fmt.Fprintf(stdout, "nan-proxy: %s → %s under gate %s (%s)\n", *listen, target.Host, gate.ID, describeLimits(declared))
	if *limitsPath != "" {
		// The override is stated on its own line, with the numbers that came
		// out of the merge: silently changing a gate's limits is exactly what
		// this process must never do.
		fmt.Fprintf(stdout, "nan-proxy: limits override %s in force: %s\n", *limitsPath, describeLimits(gate.Limits))
	}
	fmt.Fprintf(stdout, "nan-proxy: image budget %d images/month, %d credits/day, state %s\n", limits.ImagesPerMonth, limits.CreditsPerDay, statePath)
	fmt.Fprintf(stdout, "nan-proxy: retries per request %d (0 disables), response-header-timeout %s, request-timeout %s, stream-idle-timeout %s\n", retries, durationOrStatedDefault(responseHeaderTimeout, relay.DefaultResponseHeaderTimeout), durationOrUnset(requestTimeout), durationOrDisabled(streamIdle))
	fmt.Fprintf(stdout, "nan-proxy: %s\n", sweepLine(sweepInterval, sweepMaxIdle))
	if loopGuard != nil {
		// The same fact omlx states when its guard enables: the provider key and
		// the composed detector count. Disabled states nothing at all.
		fmt.Fprintf(stdout, "nan-proxy: loop guard enabled (provider %s, %d detector(s))\n", loopGuard.provider, len(loopGuard.detectors))
	}

	server := &http.Server{Addr: *listen, Handler: adminGuard(mux), ReadHeaderTimeout: 10 * time.Second}
	listener, err := net.Listen("tcp", *listen)
	if err != nil {
		return fmt.Errorf("listen on %s: %w", *listen, err)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	// SIGHUP reloads the limits source this process was started with. It is a
	// separate channel from NotifyContext's Interrupt/SIGTERM, so shutdown
	// semantics are untouched: the same signal still stops the relay the same
	// way.
	hup := make(chan os.Signal, 1)
	signal.Notify(hup, syscall.SIGHUP)
	defer signal.Stop(hup)
	go watchReloads(ctx, hup, reloader.reload)
	go sweep(service, sweepInterval, sweepMaxIdle)
	if metricsStore != nil {
		// The counters are persisted every metricsStateInterval, but only when a
		// counter changed since the last successful save: a quiet process writes
		// nothing. A failed save warns one line and moves its counter, never
		// blocking a request — the pump runs on its own goroutine.
		go metricsStatePump(ctx, metricsStateInterval, func() {
			metricsStateSaveOnce(metricsCounterMap(service), metricsSince, metricsStore, log.Printf, &service.Metrics.MetricsStateWriteFailures)
		})
	}
	go func() {
		<-ctx.Done()
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = server.Shutdown(shutdownCtx)
	}()

	if err := server.Serve(listener); err != nil && !errors.Is(err, http.ErrServerClosed) {
		return err
	}
	return nil
}

// serveMux wires the operator endpoints next to the relay. The route
// prefixes it dispatches come from relay.RoutePrefixes(), derived from the
// relay's own Paths declaration, so the served paths stay the single source
// of truth for routing and no route list is kept here twice. The operator
// endpoints it registers come from adminRoutes, the same table adminGuard
// guards: registering an admin route and guarding it are one declaration, so
// the pairing cannot drift.
func serveMux(service *relay.Server, op operatorContext) *http.ServeMux {
	mux := http.NewServeMux()
	for _, prefix := range relay.RoutePrefixes() {
		mux.Handle(prefix, withLoopGuard(service, op.loopGuard))
	}
	for _, route := range adminRoutes {
		mux.HandleFunc(route.path, route.handler(service, op))
	}
	return mux
}

// operatorContext carries the gate-derived facts the operator endpoints
// report beyond the relay's live state: the gate the relay enforces and the
// image budget in force. Built once in run() from the resolved gate and the
// resolved budget, and static for the process's lifetime. The limits
// themselves are read live from the service, so a SIGHUP reload shows up in
// /capabilities without a restart.
type operatorContext struct {
	gate   gates.Gate
	budget budget.Limits
	// loopGuard is the resolved loop-guard state (T3): nil (the default)
	// disables it entirely — no evaluation, no header, no metrics, and the
	// relay routes stay the relay itself.
	loopGuard *loopGuardState
	// countersSince is the window the /metrics counters cover (T3): the
	// snapshot's counters_since when one was loaded at startup, the process
	// start otherwise. nan_proxy_counters_since_seconds reports it.
	countersSince time.Time
}

// adminRoute is one operator endpoint: the path serveMux registers and the
// handler it serves, built from the relay the mux serves and the gate-derived
// operator context.
type adminRoute struct {
	path    string
	handler func(service *relay.Server, op operatorContext) http.HandlerFunc
}

// adminRoutes is the SINGLE SOURCE OF TRUTH for the operator surface.
// serveMux registers exactly these routes and adminGuard keeps exactly this
// set loopback-only: both derive from this one table, so a route added here
// is registered and guarded together and a future operator route cannot be
// silently unguarded under the opt-in. TestAdminRoutesAreRegisteredAndGuarded
// fails if either side stops deriving from it.
var adminRoutes = []adminRoute{
	{"/healthz", func(*relay.Server, operatorContext) http.HandlerFunc {
		return func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_, _ = io.WriteString(w, `{"ok":true}`+"\n")
		}
	}},
	{"/metrics", metricsHandler},
	{"/capabilities", capabilitiesHandler},
}

// capabilitiesHandler serves the gate-derived capability flags the relay
// enforces, so a caller can ask "what can you do?" without guessing (ODD
// gateway-production-readiness T7, S9). It is read-only and loopback-only:
// it derives from adminRoutes, so adminGuard keeps it local exactly like
// /healthz and /metrics.
func capabilitiesHandler(service *relay.Server, op operatorContext) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(capabilitiesReport(service, op))
	}
}

// capabilitiesReport is the /capabilities answer: the gate the relay
// enforces, its provider models, the routes served, the limits in force
// (null for a dimension the artifact left unstated), the capability flags
// derived from them, and the image budget the relay owns. Nothing here
// carries a credential: the gates artifact holds none, and the caller's
// Authorization header is never read.
func capabilitiesReport(service *relay.Server, op operatorContext) map[string]any {
	limits := service.Limits()
	flags := limits.Capabilities()
	// The image budget is the one number the relay owns rather than the gate,
	// so it is reported as a capability of its own.
	flags["imageBudget"] = true
	return map[string]any{
		"gate": map[string]any{
			"id":       op.gate.ID,
			"kind":     op.gate.Kind,
			"enforced": op.gate.Enforcing(),
			"upstream": op.gate.Upstream,
		},
		"provider": map[string]any{
			"id":     op.gate.Provider.ID,
			"models": op.gate.Provider.Models,
		},
		"routes": relay.Paths,
		"limits": map[string]any{
			"maxConcurrent":         limits.MaxConcurrent,
			"requestsPerMinute":     limits.RequestsPerMinute,
			"slotTtlSecs":           limits.SlotTTLSecs,
			"queueWaitMs":           queueWaitMsInForce(limits.QueueWaitMs),
			"maxQueued":             maxQueuedInForce(limits.MaxQueued),
			"maxConcurrentPerModel": limits.MaxConcurrentPerModel,
		},
		"capabilities": flags,
		"imageBudget": map[string]any{
			"imagesPerMonth": op.budget.ImagesPerMonth,
			"creditsPerDay":  op.budget.CreditsPerDay,
		},
	}
}

// metricsHandler serves the relay's counters as Prometheus text.
func metricsHandler(service *relay.Server, op operatorContext) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; version=0.0.4")
		fmt.Fprintf(w, "nan_proxy_requests_total %d\n", service.Metrics.Requests.Load())
		fmt.Fprintf(w, "nan_proxy_rejected_concurrency_total %d\n", service.Metrics.RejectedBusy.Load())
		// A request that had to wait for a slot moves its own counter, whether
		// the wait ended in admission, in a timeout refusal or in a departure:
		// it never overlaps nan_proxy_rejected_concurrency_total.
		fmt.Fprintf(w, "nan_proxy_queued_total %d\n", service.Metrics.Queued.Load())
		fmt.Fprintf(w, "nan_proxy_rejected_rate_total %d\n", service.Metrics.RejectedRate.Load())
		fmt.Fprintf(w, "nan_proxy_rejected_budget_total %d\n", service.Metrics.RejectedBudget.Load())
		// Two distinct facts, two distinct names: the transport counter moves
		// only when the upstream never answered; the response counter moves
		// only on 429/5xx answers. Neither stands in for the other.
		fmt.Fprintf(w, "nan_proxy_upstream_transport_failures_total %d\n", service.Metrics.UpstreamTransportFailures.Load())
		fmt.Fprintf(w, "nan_proxy_upstream_error_responses_total %d\n", service.Metrics.UpstreamErrorResponses.Load())
		// The retry telemetry (S6): each retryable upstream failure that triggered
		// another attempt, and each request answered with the relay's own
		// classified error because the retry budget was spent or the retry could
		// not be re-acquired under the gates. Additive — every existing name keeps
		// its own line.
		fmt.Fprintf(w, "nan_proxy_upstream_retries_total %d\n", service.Metrics.UpstreamRetries.Load())
		fmt.Fprintf(w, "nan_proxy_retry_exhausted_total %d\n", service.Metrics.RetryExhausted.Load())
		fmt.Fprintf(w, "nan_proxy_stream_interrupted_total %d\n", service.Metrics.StreamInterrupted.Load())
		// A client departure is not upstream distress: it moves its own
		// counter and never nan_proxy_stream_interrupted_total. Only a
		// departure before the terminal completion signal counts — a client
		// that closes after the signal is a clean end and moves nothing.
		fmt.Fprintf(w, "nan_proxy_stream_client_left_total %d\n", service.Metrics.StreamClientLeft.Load())
		// Response encoding validity (ODD nan-failure-observability T2): one
		// per forwarded response whose body carried invalid UTF-8, however many
		// invalid sequences it held. A valid body — including a multi-byte
		// character split across reads — never moves it.
		fmt.Fprintf(w, "nan_proxy_response_invalid_utf8_total %d\n", service.Metrics.ResponseInvalidUTF8.Load())
		// Telemetry failures (ODD nan-failure-observability T3): a usage record
		// the log could not append, and a rotation the logger could not complete.
		// Both are counted here and warned through the correlated failure lines —
		// never swallowed. The rotation counter moves by the delta observed, never
		// per request.
		fmt.Fprintf(w, "nan_proxy_usage_write_failures_total %d\n", service.Metrics.UsageWriteFailures.Load())
		fmt.Fprintf(w, "nan_proxy_usage_rotation_failures_total %d\n", service.Metrics.UsageRotationFailures.Load())
		// Metrics-state persistence (T3): the state file's own write failures —
		// one per save the pump could not complete, each warned with the path and
		// the cause — and the window the counters cover: whole seconds since the
		// window start (the snapshot's counters_since when one was loaded, the
		// process start otherwise). Additive — every existing name keeps its own
		// line.
		fmt.Fprintf(w, "nan_proxy_metrics_state_write_failures_total %d\n", service.Metrics.MetricsStateWriteFailures.Load())
		// A context that recorded no window start reads zero rather than the
		// seconds since the zero time.
		seconds := int64(0)
		if !op.countersSince.IsZero() {
			seconds = int64(time.Since(op.countersSince).Seconds())
		}
		fmt.Fprintf(w, "nan_proxy_counters_since_seconds %d\n", seconds)
		// The common metric names (unified telemetry, ODD T5/S7): the same
		// data as the counters above, under the names both proxies share.
		// Additive — every existing name keeps its own line. The mapping is
		// documented in this README and in the nan-master skill.
		fmt.Fprintf(w, "requests_total %d\n", service.Metrics.Requests.Load())
		// Failed = every refusal plus every upstream failure. The upstream
		// counters count forwarded attempts, so a retried request can move
		// this line more than once; the documented caveat says so.
		fmt.Fprintf(w, "requests_failed_total %d\n", service.Metrics.RejectedBusy.Load()+service.Metrics.RejectedRate.Load()+service.Metrics.RejectedBudget.Load()+service.Metrics.UpstreamTransportFailures.Load()+service.Metrics.UpstreamErrorResponses.Load())
		// Rejected = the proxy's own refusals before forwarding: rate,
		// concurrency and budget alike.
		fmt.Fprintf(w, "requests_rejected_total %d\n", service.Metrics.RejectedBusy.Load()+service.Metrics.RejectedRate.Load()+service.Metrics.RejectedBudget.Load())
		// The loop-guard family (T3): additive, present only when the guard is
		// enabled. The last_action fact travels as the per-action counters —
		// the Prometheus text format carries numbers, not strings, so the
		// counter of the most recent verdict moved last.
		if op.loopGuard != nil {
			evaluations, observe, inject, stop := op.loopGuard.metrics()
			fmt.Fprintf(w, "nan_proxy_loop_guard_enabled 1\n")
			fmt.Fprintf(w, "nan_proxy_loop_guard_evaluations_total %d\n", evaluations)
			fmt.Fprintf(w, "nan_proxy_loop_guard_actions_total{action=\"observe\"} %d\n", observe)
			fmt.Fprintf(w, "nan_proxy_loop_guard_actions_total{action=\"inject\"} %d\n", inject)
			fmt.Fprintf(w, "nan_proxy_loop_guard_actions_total{action=\"stop\"} %d\n", stop)
			// The per-detector detections (S6, ODD loop-guard-adapter T3): the
			// fixed label set, every value present — 0 when its detector is not
			// selected or never fired — counting the non-Observe verdicts.
			// Additive: the series above keep their own lines.
			detections := op.loopGuard.detectionsSnapshot()
			for _, label := range loopGuardDetectionLabels {
				fmt.Fprintf(w, "nan_proxy_loop_guard_detections_total{detector=\"%s\"} %d\n", label, detections[label])
			}
		}
	}
}

// metricsStatePath resolves NAN_PROXY_METRICS_STATE: unset (the default) keeps
// persistence disabled — "" — and a value that is set but empty or whitespace
// stops the process naming the variable, like every other stated tunable:
// persistence needs an explicit file path, and an empty one is a typo, never
// "off". Surrounding whitespace is not part of the path an operator meant to
// name, so it is trimmed before the check and before the path is used.
func metricsStatePath() (string, error) {
	value, ok := os.LookupEnv(metricsStateEnv)
	if !ok {
		return "", nil
	}
	trimmed := strings.TrimSpace(value)
	if trimmed == "" {
		return "", fmt.Errorf("%s is set but empty: persistence needs an explicit file path, or unset it to keep per-process counters", metricsStateEnv)
	}
	return trimmed, nil
}

// metricsStateStartup resolves the metrics-state persistence for a built relay
// (T3): it opens the store when NAN_PROXY_METRICS_STATE names a usable path —
// an unusable path degrades to per-process counters with one warning, never a
// crash loop — loads the snapshot tolerantly (a damaged file warns and starts
// at zero), seeds the relay's counters from it, and reports the window start
// the counters cover. The returned error is only the set-but-empty env rule;
// every other failure degrades and never stops the process.
func metricsStateStartup(service *relay.Server, warn func(format string, args ...any)) (*metricsstate.Store, time.Time, error) {
	path, err := metricsStatePath()
	if err != nil {
		return nil, time.Time{}, err
	}
	started := time.Now()
	if path == "" {
		return nil, started, nil
	}
	store, err := metricsstate.Open(path)
	if err != nil {
		warn("nan-proxy: metrics state %s is not usable: %v; keeping per-process counters", path, err)
		return nil, started, nil
	}
	snapshot := metricsstate.Load(path, warn)
	if snapshot.CountersSince != nil {
		started = *snapshot.CountersSince
	}
	seedMetricsCounters(service, snapshot.Counters)
	return store, started, nil
}

// metricsCounter is one /metrics counter: the name its line carries and the
// relay's atomic it reads. It is the single source of truth for both directions
// of the snapshot — seeding at startup and the periodic save — so the two can
// never drift.
type metricsCounter struct {
	name  string
	value *atomic.Int64
}

// metricsCounters lists the relay's counters in the order /metrics exposes
// them, each with the exact name its line carries. The loop-guard family is not
// here: it is opt-in detector state, not one of the relay's counters, and the
// snapshot persists the relay's counters only.
func metricsCounters(service *relay.Server) []metricsCounter {
	return []metricsCounter{
		{"nan_proxy_requests_total", &service.Metrics.Requests},
		{"nan_proxy_rejected_concurrency_total", &service.Metrics.RejectedBusy},
		{"nan_proxy_queued_total", &service.Metrics.Queued},
		{"nan_proxy_rejected_rate_total", &service.Metrics.RejectedRate},
		{"nan_proxy_rejected_budget_total", &service.Metrics.RejectedBudget},
		{"nan_proxy_upstream_transport_failures_total", &service.Metrics.UpstreamTransportFailures},
		{"nan_proxy_upstream_error_responses_total", &service.Metrics.UpstreamErrorResponses},
		{"nan_proxy_upstream_retries_total", &service.Metrics.UpstreamRetries},
		{"nan_proxy_retry_exhausted_total", &service.Metrics.RetryExhausted},
		{"nan_proxy_stream_interrupted_total", &service.Metrics.StreamInterrupted},
		{"nan_proxy_stream_client_left_total", &service.Metrics.StreamClientLeft},
		{"nan_proxy_response_invalid_utf8_total", &service.Metrics.ResponseInvalidUTF8},
		{"nan_proxy_usage_write_failures_total", &service.Metrics.UsageWriteFailures},
		{"nan_proxy_usage_rotation_failures_total", &service.Metrics.UsageRotationFailures},
		{"nan_proxy_metrics_state_write_failures_total", &service.Metrics.MetricsStateWriteFailures},
	}
}

// seedMetricsCounters adds the snapshot's values to the relay's counters, so
// every nan_proxy_*_total line is cumulative across restarts. A counter the
// snapshot does not name stays at its built value; the relay starts fresh, so
// the add is the seed.
func seedMetricsCounters(service *relay.Server, counters map[string]int64) {
	for _, counter := range metricsCounters(service) {
		if value, ok := counters[counter.name]; ok {
			counter.value.Add(value)
		}
	}
}

// metricsCounterMap builds the name→value map the snapshot persists, read live
// from the relay's counters.
func metricsCounterMap(service *relay.Server) map[string]int64 {
	counters := metricsCounters(service)
	snapshot := make(map[string]int64, len(counters))
	for _, counter := range counters {
		snapshot[counter.name] = counter.value.Load()
	}
	return snapshot
}

// metricsStateSaveOnce performs one metrics-state save attempt (T3): it
// persists the counters when one changed since the last successful save, and on
// failure warns exactly one line naming the path and the cause and moves
// nan_proxy_metrics_state_write_failures_total. It never blocks: the pump calls
// it on its own goroutine, and a failure only moves a counter.
func metricsStateSaveOnce(counters map[string]int64, since time.Time, store *metricsstate.Store, warn func(format string, args ...any), failures *atomic.Int64) {
	if _, err := store.SaveIfChanged(counters, since); err != nil {
		failures.Add(1)
		warn("nan-proxy: metrics state %s could not be saved: %v", store.Path(), err)
	}
}

// metricsStatePump runs the periodic save on its own goroutine: every interval
// it calls save, which persists the counters only when one changed. It stops
// when ctx is done.
func metricsStatePump(ctx context.Context, interval time.Duration, save func()) {
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			save()
		}
	}
}

// adminGuard answers the operator endpoints only from a loopback client. The
// opt-in for a non-loopback listen widens the relay's surface, never the
// admin endpoints: /healthz, /metrics and /capabilities stay this machine's
// window, so a request from a non-loopback remote address is refused with 403
// instead of reading process state. A loopback-bound listener admits no
// non-loopback client at all, so the guard is what keeps the admin surface
// local exactly when the operator opted into a non-loopback listen. It wraps
// the mux in run(), where the server is assembled; serveMux stays the pure
// route registration. The guarded set is adminRoutes itself — the same table
// serveMux registers — so the guard and the registration cannot drift.
func adminGuard(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if isAdminPath(r.URL.Path) && !remoteIsLoopback(r.RemoteAddr) {
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			w.WriteHeader(http.StatusForbidden)
			_, _ = io.WriteString(w, "admin endpoints are loopback-only\n")
			return
		}
		next.ServeHTTP(w, r)
	})
}

func isAdminPath(path string) bool {
	for _, route := range adminRoutes {
		if path == route.path {
			return true
		}
	}
	return false
}

// remoteIsLoopback reports whether a request's remote address is loopback.
// An address that cannot be parsed is not loopback: the safe answer is the
// refusal.
func remoteIsLoopback(remoteAddr string) bool {
	host, _, err := net.SplitHostPort(remoteAddr)
	if err != nil {
		return false
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// checkListenPolicy refuses a listen address that is not loopback unless the
// operator explicitly opted in. A relay bound to a routable address serves
// every machine that can reach it, and the audit's P0-B — protection against
// accidental remote exposure — is exactly what this prevents. The admin
// endpoints stay loopback-only under the opt-in too (adminGuard).
func checkListenPolicy(listen string) error {
	host, _, err := net.SplitHostPort(listen)
	if err != nil {
		return fmt.Errorf("--listen %q is not a host:port address: %w", listen, err)
	}
	if isLoopbackHost(host) {
		return nil
	}
	optIn, err := nonLoopbackOptIn()
	if err != nil {
		return err
	}
	if !optIn {
		return fmt.Errorf("refusing to listen on %s: a non-loopback listen address exposes the relay beyond this machine; set %s=1 to opt in (accepted: 1, true, yes, on; 0, false, no and off keep the refusal) — /healthz, /metrics and /capabilities stay loopback-only even then", listen, allowNonLoopbackEnv)
	}
	return nil
}

// isLoopbackHost reports whether a listen host is loopback: "localhost", any
// 127.0.0.0/8 address or ::1, brackets included or not — the same definition
// omlx's config uses for its own loopback policy.
func isLoopbackHost(host string) bool {
	bare := strings.TrimSuffix(strings.TrimPrefix(host, "["), "]")
	if strings.EqualFold(bare, "localhost") {
		return true
	}
	ip := net.ParseIP(bare)
	return ip != nil && ip.IsLoopback()
}

// nonLoopbackOptIn reads the explicit opt-in. Absent or empty means no
// override; only an affirmative value (1, true, yes, on, case-insensitive,
// surrounding whitespace ignored) opts in; 0, false, no and off explicitly
// turn it off; any other value is a typo and stops the process, never a
// silent enable.
func nonLoopbackOptIn() (bool, error) {
	value := strings.TrimSpace(os.Getenv(allowNonLoopbackEnv))
	if value == "" {
		return false, nil
	}
	switch strings.ToLower(value) {
	case "1", "true", "yes", "on":
		return true, nil
	case "0", "false", "no", "off":
		return false, nil
	}
	return false, fmt.Errorf("%s=%q is not an accepted opt-in value: the accepted affirmative values are 1, true, yes and on (case-insensitive, surrounding whitespace ignored); 0, false, no and off explicitly turn it off. Any other value is refused instead of silently enabling a non-loopback listen", allowNonLoopbackEnv, value)
}

// limitsReloader re-reads the limits source the relay was started with and
// applies it to the running service. With a --limits file that file is the
// source (merged over the gate declaration captured at startup, field by field,
// exactly like the startup merge); without one the gates artifact is re-read.
type limitsReloader struct {
	gatesPath  string
	limitsPath string
	provider   string
	declared   gates.Limits
	service    *relay.Server
	out        io.Writer
}

func (r *limitsReloader) source() string {
	if r.limitsPath != "" {
		return r.limitsPath
	}
	return r.gatesPath
}

func (r *limitsReloader) resolve() (gates.Limits, error) {
	if r.limitsPath != "" {
		override, err := gates.LoadLimits(r.limitsPath)
		if err != nil {
			return gates.Limits{}, err
		}
		return r.declared.Override(override, r.limitsPath)
	}
	doc, err := gates.Load(r.gatesPath)
	if err != nil {
		return gates.Limits{}, err
	}
	gate, err := doc.Enforcing(r.provider)
	if err != nil {
		return gates.Limits{}, err
	}
	// The same guard the startup path applies (T6): a reload must not swap in
	// empty limits. Emptying a gate's limits in the artifact and sending SIGHUP
	// would apply unmetered numbers at the relay level — slotsMax 0 admits every
	// request — so the named rule gates.UnmeteredRefusal runs here too, and a
	// refused reload keeps the limits in force untouched. An explicit --limits
	// override states the numbers and wins, exactly as it does at startup, so
	// the guard stays out of that path.
	if err := gates.UnmeteredRefusal(gate, false); err != nil {
		return gates.Limits{}, err
	}
	return gate.Limits, nil
}

// reload applies one reload and logs exactly one line: what changed (or that
// nothing changed), or the refusal with the offending value. A refused reload
// leaves the limits in force untouched and never stops the process.
func (r *limitsReloader) reload() {
	current := r.service.Limits()
	next, err := r.resolve()
	if err == nil {
		err = r.service.ApplyLimits(next)
	}
	if err != nil {
		fmt.Fprintf(r.out, "nan-proxy: limits reload refused (%s): %v; keeping limits in force: %s\n", r.source(), err, describeLimits(current))
		return
	}
	changes := diffLimits(current, next)
	if len(changes) == 0 {
		fmt.Fprintf(r.out, "nan-proxy: limits reload (%s): nothing changed; in force: %s\n", r.source(), describeLimits(next))
		return
	}
	fmt.Fprintf(r.out, "nan-proxy: limits reload (%s): %s; in force: %s\n", r.source(), strings.Join(changes, ", "), describeLimits(next))
}

// watchReloads runs reload for every SIGHUP until the process context ends.
func watchReloads(ctx context.Context, hup <-chan os.Signal, reload func()) {
	for {
		select {
		case <-ctx.Done():
			return
		case <-hup:
			reload()
		}
	}
}

// diffLimits describes what changed between two limits objects, deterministically
// and without exposing anything but limit numbers.
func diffLimits(before, after gates.Limits) []string {
	var changes []string
	addInt := func(name string, before, after *int) {
		if sameLimitValue(before, after) {
			return
		}
		changes = append(changes, fmt.Sprintf("%s %s -> %s", name, describeLimitValue(before), describeLimitValue(after)))
	}
	addEffective := func(name string, before, after *int, fallback int) {
		beforeValue, afterValue := fallback, fallback
		if before != nil {
			beforeValue = *before
		}
		if after != nil {
			afterValue = *after
		}
		if beforeValue == afterValue {
			return
		}
		changes = append(changes, fmt.Sprintf("%s %d -> %d", name, beforeValue, afterValue))
	}
	addInt("maxConcurrent", before.MaxConcurrent, after.MaxConcurrent)
	addInt("requestsPerMinute", before.RequestsPerMinute, after.RequestsPerMinute)
	addInt("slotTtlSecs", before.SlotTTLSecs, after.SlotTTLSecs)
	// The queue fields compare the numbers in force, defaults included: a reload
	// that restates the default as a value is not reported as a change, and a
	// change away from the default is.
	addEffective("queueWaitMs", before.QueueWaitMs, after.QueueWaitMs, relay.DefaultQueueWaitMs)
	addEffective("maxQueued", before.MaxQueued, after.MaxQueued, relay.DefaultMaxQueued)
	// The per-model cap compares the numbers as stated: unstated and stated are
	// different statements, and the diff names both.
	addInt("maxConcurrentPerModel", before.MaxConcurrentPerModel, after.MaxConcurrentPerModel)
	return changes
}

func sameLimitValue(a, b *int) bool {
	if a == nil || b == nil {
		return a == nil && b == nil
	}
	return *a == *b
}

func describeLimitValue(value *int) string {
	if value == nil {
		return "unstated"
	}
	return strconv.Itoa(*value)
}

// queueWaitMsInForce and maxQueuedInForce are the queue numbers in force: the
// stated value when the limits state one, the relay's stated default when they
// do not, so the startup and reload lines never show an unstated queue
// dimension.
func queueWaitMsInForce(value *int) int {
	if value == nil {
		return relay.DefaultQueueWaitMs
	}
	return *value
}

func maxQueuedInForce(value *int) int {
	if value == nil {
		return relay.DefaultMaxQueued
	}
	return *value
}

// withLimitsOverride resolves the numbers in force. An empty path leaves the
// gate untouched, which is what keeps a relay started exactly as before
// behaving exactly as before. A supplied file goes through the same validation a
// rendered gate gets and is merged field by field: a field the override states
// wins, a field it omits keeps what the gate declared — including the uniform
// per-model cap, which an override states as one integer or leaves to the gate.
func withLimitsOverride(gate gates.Gate, path string) (gates.Gate, error) {
	if path == "" {
		return gate, nil
	}
	override, err := gates.LoadLimits(path)
	if err != nil {
		return gates.Gate{}, err
	}
	limits, err := gate.Limits.Override(override, path)
	if err != nil {
		return gates.Gate{}, err
	}
	gate.Limits = limits
	return gate, nil
}

// budgetLimits reads the two image ceilings. An unset variable takes the
// package default; a variable that is set but unreadable stops the process,
// because a typo must not quietly become a limit nobody chose.
func budgetLimits() (budget.Limits, error) {
	images, err := positiveEnv("NAN_PROXY_IMAGES_PER_MONTH", budget.DefaultImagesPerMonth)
	if err != nil {
		return budget.Limits{}, err
	}
	credits, err := positiveEnv("NAN_PROXY_CREDITS_PER_DAY", budget.DefaultCreditsPerDay)
	if err != nil {
		return budget.Limits{}, err
	}
	return budget.Limits{ImagesPerMonth: images, CreditsPerDay: credits}, nil
}

func positiveEnv(name string, fallback int) (int, error) {
	value := os.Getenv(name)
	if value == "" {
		return fallback, nil
	}
	parsed, err := strconv.Atoi(value)
	if err != nil || parsed < 1 {
		return 0, fmt.Errorf("%s=%q is not a positive integer: an image budget is a stated limit, never a guess", name, value)
	}
	return parsed, nil
}

// nonNegativeEnv reads an optional count whose zero is a meaningful value
// (retries: 0 disables the retry path). A value that is set but unreadable
// stops the process, like every other stated limit.
func nonNegativeEnv(name string, fallback int) (int, error) {
	value := os.Getenv(name)
	if value == "" {
		return fallback, nil
	}
	parsed, err := strconv.Atoi(value)
	if err != nil || parsed < 0 {
		return 0, fmt.Errorf("%s=%q is not a non-negative integer", name, value)
	}
	return parsed, nil
}

// durationEnv reads an optional duration; unset means 0, which keeps today's
// unbounded behaviour. A value that is set but unreadable stops the process.
func durationEnv(name string) (time.Duration, error) {
	value := os.Getenv(name)
	if value == "" {
		return 0, nil
	}
	parsed, err := time.ParseDuration(value)
	if err != nil || parsed < 0 {
		return 0, fmt.Errorf("%s=%q is not a valid duration", name, value)
	}
	return parsed, nil
}

func durationOrUnset(d time.Duration) string {
	if d <= 0 {
		return "unset"
	}
	return d.String()
}

// durationOrStatedDefault states a duration in force: the stated value when
// set, or the fallback the relay takes when it is unset — an operator reading
// the startup line must see the bounded default, not an unbounded silence.
func durationOrStatedDefault(d, fallback time.Duration) string {
	if d > 0 {
		return d.String()
	}
	return fmt.Sprintf("unset (default %s)", fallback)
}

// durationOrDisabled states the stream idle bound in force: the bound when
// set, or "disabled" when the operator turned it off explicitly — the startup
// line must never render an explicit off as the stated default.
func durationOrDisabled(d time.Duration) string {
	if d > 0 {
		return d.String()
	}
	return "disabled"
}

// streamIdleTimeout reads the optional streamed-answer idle bound. Unset takes
// the stated default (relay.DefaultStreamIdleTimeout); 0 and the off family
// (off, false, no — case-insensitive, surrounding whitespace ignored) disable
// the bound explicitly; any other value must be a valid Go duration, and a
// value that is set but unreadable or negative stops the process with a
// message naming the variable, like every other stated limit (audit #8
// discipline).
func streamIdleTimeout() (time.Duration, error) {
	value := strings.TrimSpace(os.Getenv(streamIdleEnv))
	if value == "" {
		return relay.DefaultStreamIdleTimeout, nil
	}
	switch strings.ToLower(value) {
	case "0", "off", "false", "no":
		return 0, nil
	}
	parsed, err := time.ParseDuration(value)
	if err != nil || parsed < 0 {
		return 0, fmt.Errorf("%s=%q is not a valid duration: 0 (or off) disables the bound and a negative bound is meaningless", streamIdleEnv, value)
	}
	return parsed, nil
}

// budgetStatePath is where the counters live: an explicit path wins, otherwise
// the state directory, never the repository.
func budgetStatePath() string {
	if path := os.Getenv("NAN_PROXY_BUDGET_STATE"); path != "" {
		return path
	}
	return budget.DefaultStatePath()
}

// describeLimits states the limits in force, so an operator reading the startup
// line can tell an enforced number from an unstated one at a glance.
func describeLimits(limits gates.Limits) string {
	parts := make([]string, 0, 3)
	add := func(name string, value *int, unit string) {
		if value == nil {
			parts = append(parts, name+" unstated")
			return
		}
		parts = append(parts, fmt.Sprintf("%s %d%s", name, *value, unit))
	}
	add("maxConcurrent", limits.MaxConcurrent, "")
	add("requestsPerMinute", limits.RequestsPerMinute, "/min")
	add("slotTtl", limits.SlotTTLSecs, "s")
	// The queue fields are always stated, defaults included: they are the one
	// dimension with a relay-side stated default, and an operator reading the
	// line must see the wait in force even when the gate states nothing.
	parts = append(parts, fmt.Sprintf("queueWaitMs %dms", queueWaitMsInForce(limits.QueueWaitMs)))
	parts = append(parts, fmt.Sprintf("maxQueued %d", maxQueuedInForce(limits.MaxQueued)))
	// The uniform per-model cap is stated next to the other numbers in one
	// deterministic form when the limits state one; an unstated cap is no cap,
	// and the line states nothing about the dimension.
	if limits.MaxConcurrentPerModel != nil {
		parts = append(parts, fmt.Sprintf("maxConcurrentPerModel %d", *limits.MaxConcurrentPerModel))
	}
	encoded, _ := json.Marshal(parts)
	return string(encoded)
}

// sameAddress reports whether two host:port pairs name the same listener,
// treating an empty host as loopback the way net.Listen does.
func sameAddress(listen, upstream string) bool {
	normalize := func(address string) string {
		host, port, err := net.SplitHostPort(address)
		if err != nil {
			return address
		}
		if host == "" || host == "0.0.0.0" || host == "::" {
			host = "127.0.0.1"
		}
		if host == "localhost" {
			host = "127.0.0.1"
		}
		if host == "::1" {
			host = "127.0.0.1"
		}
		return net.JoinHostPort(host, port)
	}
	return normalize(listen) == normalize(upstream)
}

func sweepLine(interval, maxIdle time.Duration) string {
	return fmt.Sprintf("sweeping idle callers every %s (max idle %s)", interval, maxIdle)
}

// sweep bounds the relay's own memory: one bucket per distinct caller, evicted
// when it goes quiet. It is the same lifecycle the collector's limiter uses.
// The interval and the idle bound are the configured values (S4/T4).
func sweep(service *relay.Server, interval, maxIdle time.Duration) {
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for range ticker.C {
		service.Sweep(maxIdle)
	}
}

// sweepSettings reads the two sweep knobs. Unset takes the historical
// literals; a value that is set but unreadable or non-positive stops the
// process with a message naming the variable, never a silent fallback
// (audit #8 discipline): a zero interval would spin and a zero idle bound
// would evict every caller the moment it went quiet.
func sweepSettings() (time.Duration, time.Duration, error) {
	interval, err := positiveDurationEnv(sweepIntervalEnv, defaultSweepInterval)
	if err != nil {
		return 0, 0, err
	}
	maxIdle, err := positiveDurationEnv(sweepMaxIdleEnv, defaultSweepMaxIdle)
	if err != nil {
		return 0, 0, err
	}
	return interval, maxIdle, nil
}

// captureLimit reads the optional telemetry capture bound. Unset takes the
// historical literal (16 KiB); a value that is set but not a positive
// integer stops the process with a message naming the variable.
func captureLimit() (int, error) {
	return positiveEnv(captureLimitEnv, defaultCaptureLimit)
}

// positiveDurationEnv reads an optional duration that must be positive when
// set; unset takes the fallback. A value that is set but unreadable or
// non-positive stops the process, like every other stated limit.
func positiveDurationEnv(name string, fallback time.Duration) (time.Duration, error) {
	value := os.Getenv(name)
	if value == "" {
		return fallback, nil
	}
	parsed, err := time.ParseDuration(value)
	if err != nil || parsed <= 0 {
		return 0, fmt.Errorf("%s=%q is not a positive duration: a stated interval is a limit, never a guess", name, value)
	}
	return parsed, nil
}

// usageLogOff reports whether NAN_PROXY_USAGE_LOG carries the documented
// off-switch value: off, 0, false or no — case-insensitive, surrounding
// whitespace ignored, the same negative family the listen opt-in uses. An off
// value records nothing and creates no file; any other value is the log's
// path, exactly as before.
func usageLogOff(value string) bool {
	switch strings.ToLower(strings.TrimSpace(value)) {
	case "off", "0", "false", "no":
		return true
	}
	return false
}

// usageLogMaxBytes reads the optional cap on the usage log. Zero (unset) means
// the package default: rotation keeps a quiet month from filling the disk, and
// the cap is a size, never a loss of the record being written. A value that is
// set but not a positive integer stops the process with an actionable message
// naming the variable (audit #8): a typo must not quietly become the package
// default.
func usageLogMaxBytes() (int64, error) {
	value := os.Getenv(usageLogMaxEnv)
	if value == "" {
		return 0, nil
	}
	bytes, err := strconv.ParseInt(value, 10, 64)
	if err != nil || bytes <= 0 {
		return 0, fmt.Errorf("%s=%q is not a positive integer: a stated cap is a limit, never a guess; unset keeps the package default (%d bytes)", usageLogMaxEnv, value, telemetry.DefaultMaxBytes)
	}
	return bytes, nil
}

// ── The loop guard (T3, S2/S3/S4/S6) ───────────────────────────────────────
//
// The nan proxy embeds the loop-guard action contract the omlx proxy already
// speaks — the same wire contract, header names included, so a caller needs no
// provider-specific logic. The detectors are a Go mirror of the loop-guard
// crate's pure detectors (this proxy is Go; the crate is Rust): signals in, a
// verdict out, the first non-Observe verdict wins, composition over
// inheritance. No new service, no new thread: every evaluation runs on the
// serving goroutine, before the relay's admission, so a stop refuses without
// a slot and without the upstream.
//
// The signals come only from data the proxy already has — the request line
// and an optional client-declared tool-signature header, the proxy-observed
// turn/tool counters and the documented body-size/4 token estimate taken from
// the request's Content-Length (the body is never read or rewritten here).
// Conversation contents are never parsed; unknown fields stay unknown, never 0.

// loopGuardHeader is the wire contract both proxies share: the additive
// response header carrying the guard's action ("inject" on a proxied answer,
// "stop" on a refusal). The break prompt never rides the wire — it lives in
// the proxy's config and the client adapter carries its own copy.
const loopGuardHeader = "X-Omlx-Loop-Guard"

// loopGuardSignatureHeader is the client-declared tool signature, the same
// header omlx reads: when present it is the signature the detectors compare;
// without it the request line (METHOD path) is the only non-conversation
// signature the proxy can see — unless the opt-in declared-signature policy
// (NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE, T3b/S3) keeps the unsigned request
// unknown instead.
const loopGuardSignatureHeader = "X-Omlx-Tool-Signature"

// defaultLoopGuardInjectPrompt is the break prompt the Inject action names
// (S3): identical to omlx's DEFAULT_LOOP_GUARD_INJECT_PROMPT, so both proxies
// speak one contract. The operator may replace it with
// NAN_LOOP_GUARD_INJECT_PROMPT.
const defaultLoopGuardInjectPrompt = "Detecté un bucle: repites la misma herramienta sin progreso. Cambia de estrategia o resume."

// loopGuardHistoryBound is the bounded signal history the detectors evaluate
// against: the most recent signals, oldest first. The bound keeps the memory
// flat regardless of how long the relay runs (the same bound omlx carries).
const loopGuardHistoryBound = 64

// loopGuardCycleMaxPeriodBound is the upper bound on the cycle detector's
// max period — the same bound the crate's CycleDetector::MAX_PERIOD carries
// (ODD loop-guard-adapter T5, advisories R2-001/R4-2): the evaluated period
// range and the per-evaluation work stay bounded. Whether the cycle config's
// prerequisite (max_period × min_repetitions − 1) fits the bounded 64-entry
// history is the startup reachability check's job, not this bound's.
const loopGuardCycleMaxPeriodBound = 32

// The action names a verdict carries, as the metric label and the wire header
// value spell them.
const (
	loopActionObserve = "observe"
	loopActionInject  = "inject"
	loopActionStop    = "stop"
)

// loopGuardDetectionLabels is the fixed /metrics label set the per-detector
// detections counter publishes (S6, ODD loop-guard-adapter T3): one value per
// detector, in evaluation order, every one present while the guard is enabled
// — 0 when its detector is not selected or never fired. The labels are the
// detectors' machine names verbatim — the crate's name() values, the same
// names omlx's /stats detectors/fired report.
var loopGuardDetectionLabels = []string{"repeat-signature", "burn-rate", "no-progress", "cycle"}

// loopSignal is one observation of agent/tool activity, the mirror of the
// loop-guard crate's Signal: every field the proxy cannot know is nil
// (unknown ≠ 0), and the timestamp is the caller-injected monotonic elapsed
// time — the detectors never read a clock of their own.
type loopSignal struct {
	signature *uint64
	turnIndex uint64
	toolCount uint64
	tokensIn  *uint64
	timestamp time.Duration
}

// loopVerdict is a detector's answer for one signal: the action it requests,
// the detector that produced it and, for a stop, the human-readable reason.
type loopVerdict struct {
	action   string
	reason   string
	detector string
}

// loopDetector is the pure detector contract: signals in, verdict out. The
// composition is ordered — the first non-Observe verdict wins — and no
// detector reads anything but the signals it is given.
type loopDetector interface {
	name() string
	// minHistory is the detector's prerequisite (S4, the mirror of the crate's
	// LoopDetector::min_history): the history entries it needs before the
	// policy evaluates it. The policy skips a detector whose prerequisite
	// exceeds the history length — the detector is not called and contributes
	// nothing. The original detectors declare no prerequisite (0).
	minHistory() uint64
	evaluate(signal loopSignal, history []loopSignal) loopVerdict
}

// repeatSignatureDetector fires when the same tool signature repeats N
// consecutive times. An unknown signature breaks the run, and a current
// signal with an unknown signature never fires.
type repeatSignatureDetector struct {
	threshold uint64
	stopAfter *uint64
}

func (d repeatSignatureDetector) name() string { return "repeat-signature" }

// minHistory declares no prerequisite (S4): the detector evaluates exactly as
// it always has, at any history length.
func (d repeatSignatureDetector) minHistory() uint64 { return 0 }

func (d repeatSignatureDetector) evaluate(signal loopSignal, history []loopSignal) loopVerdict {
	if signal.signature == nil {
		return loopVerdict{action: loopActionObserve}
	}
	count := uint64(1)
	for i := len(history) - 1; i >= 0; i-- {
		if history[i].signature == nil || *history[i].signature != *signal.signature {
			break
		}
		count++
	}
	if d.stopAfter != nil && count >= *d.stopAfter {
		return loopVerdict{
			action:   loopActionStop,
			reason:   fmt.Sprintf("%d identical tool signatures in a row (stop threshold %d)", count, *d.stopAfter),
			detector: d.name(),
		}
	}
	if count >= d.threshold {
		return loopVerdict{action: loopActionInject, detector: d.name()}
	}
	return loopVerdict{action: loopActionObserve}
}

// burnRateDetector fires when input tokens accumulate past a threshold within
// a window without a new tool signature. Signals with unknown tokens_in
// contribute nothing — missing tokens are never treated as zero burn.
type burnRateDetector struct {
	window      time.Duration
	maxTokensIn uint64
	stopAfter   *uint64
}

func (d burnRateDetector) name() string { return "burn-rate" }

// minHistory declares no prerequisite (S4): the detector evaluates exactly as
// it always has, at any history length.
func (d burnRateDetector) minHistory() uint64 { return 0 }

func (d burnRateDetector) evaluate(signal loopSignal, history []loopSignal) loopVerdict {
	if signal.signature == nil {
		return loopVerdict{action: loopActionObserve}
	}
	var sum uint64
	if signal.tokensIn != nil {
		sum = saturatingAddU64(sum, *signal.tokensIn)
	}
	for i := len(history) - 1; i >= 0; i-- {
		past := history[i]
		if saturatingSubDuration(signal.timestamp, past.timestamp) > d.window {
			break
		}
		if past.signature == nil || *past.signature != *signal.signature {
			// A different (or unknown) signature is progress: reset.
			break
		}
		if past.tokensIn != nil {
			sum = saturatingAddU64(sum, *past.tokensIn)
		}
	}
	if d.stopAfter != nil && sum >= *d.stopAfter {
		return loopVerdict{
			action:   loopActionStop,
			reason:   fmt.Sprintf("%d input tokens burned in window without a new signature (stop threshold %d)", sum, *d.stopAfter),
			detector: d.name(),
		}
	}
	if sum >= d.maxTokensIn {
		return loopVerdict{action: loopActionInject, detector: d.name()}
	}
	return loopVerdict{action: loopActionObserve}
}

// noProgressDetector fires when turn/tool counts grow past a limit while the
// tool signature stays unchanged. The measured span runs from the first
// signal of the current signature run to the current signal; a signature
// change resets the spans, and without a baseline the detector stays observe.
type noProgressDetector struct {
	maxTurnSpan uint64
	maxToolSpan uint64
	stopAfter   *uint64
}

func (d noProgressDetector) name() string { return "no-progress" }

// minHistory declares no prerequisite (S4): the detector evaluates exactly as
// it always has, at any history length.
func (d noProgressDetector) minHistory() uint64 { return 0 }

func (d noProgressDetector) evaluate(signal loopSignal, history []loopSignal) loopVerdict {
	if signal.signature == nil || len(history) == 0 {
		return loopVerdict{action: loopActionObserve}
	}
	runStart := 0
	for i := len(history) - 1; i >= 0; i-- {
		if history[i].signature == nil || *history[i].signature != *signal.signature {
			runStart = i + 1
			break
		}
	}
	if runStart >= len(history) {
		// The current signature has no earlier occurrence: no baseline.
		return loopVerdict{action: loopActionObserve}
	}
	base := history[runStart]
	turnSpan := saturatingSubU64(signal.turnIndex, base.turnIndex)
	toolSpan := saturatingSubU64(signal.toolCount, base.toolCount)
	if turnSpan < d.maxTurnSpan && toolSpan < d.maxToolSpan {
		return loopVerdict{action: loopActionObserve}
	}
	observed := max(turnSpan, toolSpan)
	if d.stopAfter != nil && observed >= *d.stopAfter {
		return loopVerdict{
			action:   loopActionStop,
			reason:   fmt.Sprintf("no signature change across %d turns / %d tool calls (stop threshold %d)", turnSpan, toolSpan, *d.stopAfter),
			detector: d.name(),
		}
	}
	return loopVerdict{action: loopActionInject, detector: d.name()}
}

// cycleDetector fires when a block of tool signatures repeats at the end of
// the signal sequence — the A-B-A-B pattern and longer cycles (ODD
// loop-guard-adapter T3, S2). The inspected sequence is the caller-supplied
// history (oldest first) followed by the current signal: for each candidate
// period p in 2..=maxPeriod it counts the trailing consecutive blocks of
// length p that are element-wise identical, ending at the current signal;
// every signature in the inspected window must be known — a nil signature
// disqualifies that period (unknown is never a confirmed repeat) — and the
// period-p block must hold at least two distinct signature values (an
// all-identical block is repeat-signature's job and never fires cycle). The
// valid period with the most repetitions wins (ties keep the smallest period)
// and fires when repetitions reach minRepetitions: Stop when stopAfter is set
// and the repetitions reach it, otherwise Inject with the configured break
// prompt. Evaluation allocates nothing beyond the verdict and reads no clock.
type cycleDetector struct {
	minRepetitions uint64
	maxPeriod      uint64
	stopAfter      *uint64
}

func (d cycleDetector) name() string { return "cycle" }

// minHistory is the detector's prerequisite (S4): the worst-case period needs
// maxPeriod entries per repetition and the current signal is the one entry
// beyond the history. Both parameters are validated >= 2, so the product is
// >= 4 and the subtraction never underflows.
func (d cycleDetector) minHistory() uint64 {
	return d.maxPeriod*d.minRepetitions - 1
}

func (d cycleDetector) evaluate(signal loopSignal, history []loopSignal) loopVerdict {
	// The sequence is the history (oldest first) followed by the current
	// signal, read through an index — no allocation. Index len(history) is the
	// current signal.
	seqLen := len(history) + 1
	seq := func(i int) *uint64 {
		if i < len(history) {
			return history[i].signature
		}
		return signal.signature
	}

	bestRepetitions := uint64(0)
	bestPeriod := uint64(0)
	bestSet := false

	for period := uint64(2); period <= d.maxPeriod; period++ {
		// A repeat needs at least two period-p blocks in the sequence. The
		// crate writes this seqLen < 2*period; the division form is the same
		// condition (period > seqLen/2) without the multiplication overflow.
		if period > uint64(seqLen)/2 {
			continue
		}
		// Count the trailing consecutive blocks of length period that are
		// element-wise identical, walking back from the current signal. A nil
		// signature never matches (unknown != identical) and stops the walk.
		repetitions := uint64(1)
		start := seqLen - int(period)
		for start >= int(period) {
			identical := true
			for j := 0; j < int(period); j++ {
				a, b := seq(start-int(period)+j), seq(start+j)
				if a == nil || b == nil || *a != *b {
					identical = false
					break
				}
			}
			if !identical {
				break
			}
			repetitions++
			start -= int(period)
		}
		// Every signature in the inspected window (the trailing run of blocks)
		// must be known: a nil anywhere disqualifies the period (unknown is
		// never a confirmed repeat).
		nilInWindow := false
		for i := start; i < seqLen; i++ {
			if seq(i) == nil {
				nilInWindow = true
				break
			}
		}
		if nilInWindow {
			continue
		}
		// The period-p block must hold at least two distinct signature values:
		// an all-identical block is repeat-signature's job. Every block in the
		// run is element-wise identical to the last, so inspecting the last
		// block decides it.
		first := seq(seqLen - int(period))
		distinct := false
		for i := seqLen - int(period) + 1; i < seqLen; i++ {
			other := seq(i)
			if other == nil || *other != *first {
				distinct = true
				break
			}
		}
		if !distinct {
			continue
		}
		// The period with the most repetitions wins; ties keep the smallest
		// period (the iteration ascends and the replacement is strict).
		if !bestSet || repetitions > bestRepetitions {
			bestRepetitions, bestPeriod, bestSet = repetitions, period, true
		}
	}

	if !bestSet || bestRepetitions < d.minRepetitions {
		return loopVerdict{action: loopActionObserve}
	}
	if d.stopAfter != nil && bestRepetitions >= *d.stopAfter {
		return loopVerdict{
			action:   loopActionStop,
			reason:   fmt.Sprintf("%d repetitions of a %d-step tool-signature cycle (stop threshold %d)", bestRepetitions, bestPeriod, *d.stopAfter),
			detector: d.name(),
		}
	}
	return loopVerdict{action: loopActionInject, detector: d.name()}
}

// loopGuardState is the loop-guard runtime state: the composed policy, the
// bounded signal history and the observability counters behind the /metrics
// family. Opt-in — operatorContext holds nil (the default) and the relay
// behaves byte-identically to a build without it.
type loopGuardState struct {
	provider     string
	detectors    []loopDetector
	injectPrompt string
	// requireToolSignature is the opt-in declared-signature policy (T3b, S3):
	// when true, an unsigned request stays unknown (nil signature) instead of
	// signing with the request line — the detectors' unknown handling breaks
	// the run instead of counting a false repeat. Default false: the request
	// line keeps standing in, the legacy behavior unchanged.
	requireToolSignature bool
	start                time.Time

	// mu guards everything below: the history, the proxy-observed counters and
	// the verdict counters. Evaluation itself is pure and runs outside the lock
	// on the snapshot the caller took, the same shape omlx carries.
	mu          sync.Mutex
	history     []loopSignal
	turns       uint64
	tools       uint64
	evaluations uint64
	observes    uint64
	injects     uint64
	stops       uint64
	// detections counts the non-Observe verdicts per detector, keyed by the
	// /metrics label value (the fixed set loopGuardDetectionLabels names).
	detections map[string]uint64
}

// buildSignal builds the signal for one served request from data the proxy
// already has (S5): the tool-signature hash — the client-declared
// X-Omlx-Tool-Signature header when present; without it the request line
// (METHOD path) stands in as the signature, unless the opt-in
// declared-signature policy (requireToolSignature, T3b/S3) keeps the request
// unknown instead (nil signature) — the detectors' unknown handling then
// breaks the run instead of counting a false repeat; the proxy-observed turn
// and tool counters; the documented body-size/4 estimate as tokens_in, taken
// from the request's Content-Length without reading the body (unknown stays
// unknown, never 0); and the caller-injected monotonic timestamp.
func (g *loopGuardState) buildSignal(r *http.Request) loopSignal {
	declared := strings.TrimSpace(r.Header.Get(loopGuardSignatureHeader))
	// The signature is the declared tool call when there is one. Without it
	// the request line stands in — the only non-conversation signature the
	// proxy can see — unless the declared-signature policy keeps the request
	// unknown (nil) instead.
	var signature *uint64
	if declared != "" {
		hashed := hashLoopSignature(declared)
		signature = &hashed
	} else if !g.requireToolSignature {
		hashed := hashLoopSignature(r.Method + " " + r.URL.Path)
		signature = &hashed
	}
	g.mu.Lock()
	g.turns++
	turnIndex := g.turns
	toolCount := g.tools
	if declared != "" {
		g.tools++
		toolCount = g.tools
	}
	g.mu.Unlock()

	signal := loopSignal{
		signature: signature,
		turnIndex: turnIndex,
		toolCount: toolCount,
		timestamp: time.Since(g.start),
	}
	if r.ContentLength > 0 {
		tokens := uint64(r.ContentLength) / 4
		signal.tokensIn = &tokens
	}
	return signal
}

// historySnapshot returns the chronological history of recent signals
// (excluding the current one), for the policy evaluation.
func (g *loopGuardState) historySnapshot() []loopSignal {
	g.mu.Lock()
	defer g.mu.Unlock()
	return slices.Clone(g.history)
}

// evaluate runs the composed policy: the detectors in fixed order, the first
// non-Observe verdict wins, and with none firing the verdict is Observe.
// Prerequisite gating (S4, the mirror of LoopPolicy::evaluate): a detector
// whose minHistory exceeds the history length is skipped — it is not called
// and contributes nothing. The original detectors declare no prerequisite
// (minHistory 0) and evaluate exactly as before.
func (g *loopGuardState) evaluate(signal loopSignal, history []loopSignal) loopVerdict {
	for _, detector := range g.detectors {
		if detector.minHistory() > uint64(len(history)) {
			continue
		}
		if verdict := detector.evaluate(signal, history); verdict.action != loopActionObserve {
			return verdict
		}
	}
	return loopVerdict{action: loopActionObserve}
}

// record stores one evaluated request: the signal joins the bounded history,
// the evaluation count advances, and the verdict's action moves its counter.
func (g *loopGuardState) record(signal loopSignal, verdict loopVerdict) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if len(g.history) == loopGuardHistoryBound {
		copy(g.history, g.history[1:])
		g.history[loopGuardHistoryBound-1] = signal
	} else {
		g.history = append(g.history, signal)
	}
	g.evaluations++
	switch verdict.action {
	case loopActionInject:
		g.injects++
	case loopActionStop:
		g.stops++
	default:
		g.observes++
	}
	if verdict.action != loopActionObserve {
		// The per-detector counter (S6): the /metrics label is the detector's
		// machine name verbatim — the crate's name() value, the same name
		// omlx's /stats detectors/fired report.
		g.detections[verdict.detector]++
	}
}

// metrics reports the /metrics family: the evaluation count and the one
// counter per action.
func (g *loopGuardState) metrics() (evaluations, observe, inject, stop uint64) {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.evaluations, g.observes, g.injects, g.stops
}

// detectionsSnapshot reports the per-detector non-Observe verdict counts keyed
// by the /metrics label value (the fixed set loopGuardDetectionLabels names),
// for the /metrics family.
func (g *loopGuardState) detectionsSnapshot() map[string]uint64 {
	g.mu.Lock()
	defer g.mu.Unlock()
	out := make(map[string]uint64, len(g.detections))
	for label, count := range g.detections {
		out[label] = count
	}
	return out
}

// loopGuardFromEnv resolves the NAN_LOOP_GUARD_* configuration and builds the
// guard state, or nil when the guard is disabled (the default) — the additive
// contract: nothing is evaluated and nothing changes until the operator opts
// in. Every value that is set but invalid is refused with an error naming the
// variable, never silently defaulted (audit #8 discipline), and the refusal
// happens whatever the enabled switch says: a typo is a typo even on a
// disabled guard.
func loopGuardFromEnv() (*loopGuardState, error) {
	enabled, err := loopGuardBoolEnv(loopGuardEnabledEnv)
	if err != nil {
		return nil, err
	}
	// The opt-in declared-signature policy (T3b, S3): a guard-level knob like
	// provider and inject_prompt — set-but-invalid is refused whatever the
	// enabled switch says, like every other value in the family.
	requireToolSignature, err := loopGuardBoolEnv(loopGuardRequireSignatureEnv)
	if err != nil {
		return nil, err
	}
	provider := os.Getenv(loopGuardProviderEnv)
	if provider == "" {
		provider = "nan"
	}
	injectPrompt := os.Getenv(loopGuardInjectPromptEnv)
	if injectPrompt == "" {
		injectPrompt = defaultLoopGuardInjectPrompt
	}

	var detectors []loopDetector

	// The repeat-signature detector: the selector selects it, the parameters
	// carry its thresholds at omlx's defaults (3, no stop).
	repeatSelected, err := loopGuardBoolEnv(loopGuardRepeatEnv)
	if err != nil {
		return nil, err
	}
	threshold, thresholdSet, err := loopGuardUintEnv(loopGuardRepeatThreshEnv)
	if err != nil {
		return nil, err
	}
	repeatStop, repeatStopSet, err := loopGuardUintEnv(loopGuardRepeatStopEnv)
	if err != nil {
		return nil, err
	}
	if thresholdSet && !repeatSelected {
		return nil, loopGuardOrphanParam(loopGuardRepeatThreshEnv, loopGuardRepeatEnv)
	}
	if repeatStopSet && !repeatSelected {
		return nil, loopGuardOrphanParam(loopGuardRepeatStopEnv, loopGuardRepeatEnv)
	}
	if repeatSelected {
		resolved := uint64(3)
		if thresholdSet {
			resolved = threshold
		}
		if resolved < 2 {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= 2: a repeat threshold below 2 can never distinguish a run from a single call", loopGuardRepeatThreshEnv, resolved)
		}
		var stopAfter *uint64
		if repeatStopSet {
			if repeatStop < resolved {
				return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= %s=%d: a stop threshold below the firing threshold can never be reached first", loopGuardRepeatStopEnv, repeatStop, loopGuardRepeatThreshEnv, resolved)
			}
			stopAfter = &repeatStop
		}
		detectors = append(detectors, repeatSignatureDetector{threshold: resolved, stopAfter: stopAfter})
	}

	// The burn-rate detector: the selector selects it, the parameters carry the
	// window and the token threshold at omlx's defaults (60s, 100000, no stop).
	burnSelected, err := loopGuardBoolEnv(loopGuardBurnEnv)
	if err != nil {
		return nil, err
	}
	window, windowSet, err := loopGuardUintEnv(loopGuardBurnWindowEnv)
	if err != nil {
		return nil, err
	}
	maxTokens, maxTokensSet, err := loopGuardUintEnv(loopGuardBurnMaxEnv)
	if err != nil {
		return nil, err
	}
	burnStop, burnStopSet, err := loopGuardUintEnv(loopGuardBurnStopEnv)
	if err != nil {
		return nil, err
	}
	if windowSet && !burnSelected {
		return nil, loopGuardOrphanParam(loopGuardBurnWindowEnv, loopGuardBurnEnv)
	}
	if maxTokensSet && !burnSelected {
		return nil, loopGuardOrphanParam(loopGuardBurnMaxEnv, loopGuardBurnEnv)
	}
	if burnStopSet && !burnSelected {
		return nil, loopGuardOrphanParam(loopGuardBurnStopEnv, loopGuardBurnEnv)
	}
	if burnSelected {
		resolvedWindow := uint64(60)
		if windowSet {
			resolvedWindow = window
		}
		if resolvedWindow == 0 {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be > 0: a zero window would admit nothing", loopGuardBurnWindowEnv, resolvedWindow)
		}
		resolvedMax := uint64(100000)
		if maxTokensSet {
			resolvedMax = maxTokens
		}
		if resolvedMax == 0 {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be > 0: a zero token threshold would fire on unknown burn", loopGuardBurnMaxEnv, resolvedMax)
		}
		var stopAfter *uint64
		if burnStopSet {
			if burnStop < resolvedMax {
				return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= %s=%d: a stop threshold below the firing threshold can never be reached first", loopGuardBurnStopEnv, burnStop, loopGuardBurnMaxEnv, resolvedMax)
			}
			stopAfter = &burnStop
		}
		detectors = append(detectors, burnRateDetector{window: time.Duration(resolvedWindow) * time.Second, maxTokensIn: resolvedMax, stopAfter: stopAfter})
	}

	// The no-progress detector: the selector selects it, the parameters carry
	// the span limits at omlx's defaults (50 turns, 100 tool calls, no stop).
	noProgressSelected, err := loopGuardBoolEnv(loopGuardNoProgressEnv)
	if err != nil {
		return nil, err
	}
	turnSpan, turnSpanSet, err := loopGuardUintEnv(loopGuardNoProgTurnEnv)
	if err != nil {
		return nil, err
	}
	toolSpan, toolSpanSet, err := loopGuardUintEnv(loopGuardNoProgToolEnv)
	if err != nil {
		return nil, err
	}
	noProgressStop, noProgressStopSet, err := loopGuardUintEnv(loopGuardNoProgStopEnv)
	if err != nil {
		return nil, err
	}
	if turnSpanSet && !noProgressSelected {
		return nil, loopGuardOrphanParam(loopGuardNoProgTurnEnv, loopGuardNoProgressEnv)
	}
	if toolSpanSet && !noProgressSelected {
		return nil, loopGuardOrphanParam(loopGuardNoProgToolEnv, loopGuardNoProgressEnv)
	}
	if noProgressStopSet && !noProgressSelected {
		return nil, loopGuardOrphanParam(loopGuardNoProgStopEnv, loopGuardNoProgressEnv)
	}
	if noProgressSelected {
		resolvedTurn := uint64(50)
		if turnSpanSet {
			resolvedTurn = turnSpan
		}
		resolvedTool := uint64(100)
		if toolSpanSet {
			resolvedTool = toolSpan
		}
		if resolvedTurn == 0 || resolvedTool == 0 {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d and %s=%d must be > 0: a zero span limit would fire on the first signal", loopGuardNoProgTurnEnv, resolvedTurn, loopGuardNoProgToolEnv, resolvedTool)
		}
		var stopAfter *uint64
		if noProgressStopSet {
			largest := max(resolvedTurn, resolvedTool)
			if noProgressStop < largest {
				return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= span limit %d: a stop threshold below the span limits can never be reached first", loopGuardNoProgStopEnv, noProgressStop, largest)
			}
			stopAfter = &noProgressStop
		}
		detectors = append(detectors, noProgressDetector{maxTurnSpan: resolvedTurn, maxToolSpan: resolvedTool, stopAfter: stopAfter})
	}

	// The cycle detector (ODD loop-guard-adapter T3, S2/S3): the selector
	// selects it, the parameters carry min_repetitions and max_period at the
	// crate's defaults (2 and 4), stop_after unset — the additive extension,
	// composed after no-progress in the fixed evaluation order.
	cycleSelected, err := loopGuardBoolEnv(loopGuardCycleEnv)
	if err != nil {
		return nil, err
	}
	cycleMinReps, cycleMinRepsSet, err := loopGuardUintEnv(loopGuardCycleMinRepsEnv)
	if err != nil {
		return nil, err
	}
	cycleMaxPeriod, cycleMaxPeriodSet, err := loopGuardUintEnv(loopGuardCycleMaxPeriodEnv)
	if err != nil {
		return nil, err
	}
	cycleStop, cycleStopSet, err := loopGuardUintEnv(loopGuardCycleStopEnv)
	if err != nil {
		return nil, err
	}
	if cycleMinRepsSet && !cycleSelected {
		return nil, loopGuardOrphanParam(loopGuardCycleMinRepsEnv, loopGuardCycleEnv)
	}
	if cycleMaxPeriodSet && !cycleSelected {
		return nil, loopGuardOrphanParam(loopGuardCycleMaxPeriodEnv, loopGuardCycleEnv)
	}
	if cycleStopSet && !cycleSelected {
		return nil, loopGuardOrphanParam(loopGuardCycleStopEnv, loopGuardCycleEnv)
	}
	if cycleSelected {
		resolvedMinReps := uint64(2)
		if cycleMinRepsSet {
			resolvedMinReps = cycleMinReps
		}
		if resolvedMinReps < 2 {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= 2: a cycle of fewer than two repetitions is a single block, never a cycle", loopGuardCycleMinRepsEnv, resolvedMinReps)
		}
		resolvedMaxPeriod := uint64(4)
		if cycleMaxPeriodSet {
			resolvedMaxPeriod = cycleMaxPeriod
		}
		if resolvedMaxPeriod < 2 {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= 2: a period below 2 is a single signature, which is repeat-signature's job", loopGuardCycleMaxPeriodEnv, resolvedMaxPeriod)
		}
		// T5 bounds (advisories R2-001/R4-1/R4-2, S3/S8): the period stays at
		// the crate's bound so the evaluated period range and the
		// prerequisite arithmetic stay finite, and the prerequisite (max_period
		// × min_repetitions − 1) must fit the bounded history — a config whose
		// prerequisite exceeds the 64-entry history (product above 65) would be
		// gated out forever while the metrics list it active. The comparison is
		// overflow-safe: it divides the bound-plus-one by the period
		// (resolvedMaxPeriod >= 2 above) instead of multiplying the unbounded
		// min_repetitions, so a huge value is refused without wrapping.
		if resolvedMaxPeriod > loopGuardCycleMaxPeriodBound {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be <= %d: a period above the bound grows the evaluated period range and the prerequisite arithmetic without bound", loopGuardCycleMaxPeriodEnv, resolvedMaxPeriod, loopGuardCycleMaxPeriodBound)
		}
		if resolvedMinReps > (loopGuardHistoryBound+1)/resolvedMaxPeriod {
			return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d and %s=%d need more history than the proxy retains: the cycle prerequisite (max_period × min_repetitions − 1) must fit the %d-entry loop-guard history bound (product at most 65), else the detector is gated out forever while diagnostics list it active", loopGuardCycleMinRepsEnv, resolvedMinReps, loopGuardCycleMaxPeriodEnv, resolvedMaxPeriod, loopGuardHistoryBound)
		}
		var stopAfter *uint64
		if cycleStopSet {
			if cycleStop < resolvedMinReps {
				return nil, fmt.Errorf("invalid loop_guard configuration: %s=%d must be >= %s=%d: a stop threshold below the firing threshold can never be reached first", loopGuardCycleStopEnv, cycleStop, loopGuardCycleMinRepsEnv, resolvedMinReps)
			}
			stopAfter = &cycleStop
		}
		detectors = append(detectors, cycleDetector{minRepetitions: resolvedMinReps, maxPeriod: resolvedMaxPeriod, stopAfter: stopAfter})
	}

	if !enabled {
		return nil, nil
	}
	return &loopGuardState{
		provider:             provider,
		detectors:            detectors,
		injectPrompt:         injectPrompt,
		requireToolSignature: requireToolSignature,
		detections:           map[string]uint64{},
		start:                time.Now(),
	}, nil
}

// loopGuardBoolEnv reads an optional NAN_LOOP_GUARD_* boolean. Unset means
// false; only an affirmative value (1, true, yes, on — case-insensitive,
// surrounding whitespace ignored) is affirmative; 0, false, no and off are
// negative; any other value is a typo and stops the process, never a silent
// enable (the same value matrix the listen opt-in carries).
func loopGuardBoolEnv(name string) (bool, error) {
	value := strings.TrimSpace(os.Getenv(name))
	if value == "" {
		return false, nil
	}
	switch strings.ToLower(value) {
	case "1", "true", "yes", "on":
		return true, nil
	case "0", "false", "no", "off":
		return false, nil
	}
	return false, fmt.Errorf("invalid loop_guard configuration: %s=%q is not an accepted boolean: the accepted affirmative values are 1, true, yes and on (case-insensitive, surrounding whitespace ignored); 0, false, no and off are negative. Any other value is refused instead of silently enabling", name, value)
}

// loopGuardUintEnv reads an optional non-negative integer. Unset comes back as
// not-set; a value that is set but unreadable stops the process with a message
// naming the variable.
func loopGuardUintEnv(name string) (value uint64, set bool, err error) {
	raw := os.Getenv(name)
	if raw == "" {
		return 0, false, nil
	}
	parsed, err := strconv.ParseUint(raw, 10, 64)
	if err != nil {
		return 0, true, fmt.Errorf("invalid loop_guard configuration: %s=%q is not a non-negative integer", name, raw)
	}
	return parsed, true, nil
}

// loopGuardOrphanParam refuses a detector parameter stated without its
// selector: the selector is the one way to select a detector, so a parameter
// on its own is a config mistake, never a silent selection.
func loopGuardOrphanParam(param, selector string) error {
	return fmt.Errorf("invalid loop_guard configuration: %s is set but %s does not select its detector", param, selector)
}

// withLoopGuard wraps the relay with the loop-guard evaluation (T3): the
// signal is built and evaluated before the relay's admission, so a stop
// refuses without a slot and without the upstream, and an inject marker rides
// the proxied answer as an additive header. A nil guard (the default) returns
// the relay untouched — the byte-identical disabled contract.
func withLoopGuard(next http.Handler, guard *loopGuardState) http.Handler {
	if guard == nil {
		return next
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Only the served routes are evaluated: an unknown path under a declared
		// prefix is the relay's 404, not a tool call, and must not pollute the
		// signal history.
		if !slices.Contains(relay.Paths, r.URL.Path) {
			next.ServeHTTP(w, r)
			return
		}
		signal := guard.buildSignal(r)
		verdict := guard.evaluate(signal, guard.historySnapshot())
		guard.record(signal, verdict)
		switch verdict.action {
		case loopActionStop:
			w.Header().Set(loopGuardHeader, loopActionStop)
			writeLoopGuardStop(w, verdict.reason)
		case loopActionInject:
			// The marker rides the proxied answer as an additive header: the body
			// is never rewritten — the client adapter reads the marker and decides
			// how to deliver the break prompt (the prompt text itself lives in the
			// proxy's config, never on the wire).
			w.Header().Set(loopGuardHeader, loopActionInject)
			next.ServeHTTP(w, r)
		default:
			next.ServeHTTP(w, r)
		}
	})
}

// writeLoopGuardStop refuses with 409 and the reason, in the same shape omlx's
// stop carries: the caller's own error envelope, nothing invented.
func writeLoopGuardStop(w http.ResponseWriter, reason string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusConflict)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"error": map[string]any{"message": reason},
	})
}

// hashLoopSignature hashes one tool-call signature into the u64 the detectors
// compare. Deterministic within and across processes (FNV-1a): the same
// signature always hashes the same, so the repeat detector sees a run. The
// hash is process-local evidence — the wire contract is the header, not the
// hash value.
func hashLoopSignature(text string) uint64 {
	hasher := fnv.New64a()
	_, _ = hasher.Write([]byte(text))
	return hasher.Sum64()
}

// saturatingAddU64 and saturatingSubU64 mirror the crate's saturating
// arithmetic: a counter never wraps, it sticks at the bound.
func saturatingAddU64(a, b uint64) uint64 {
	sum := a + b
	if sum < a {
		return math.MaxUint64
	}
	return sum
}

func saturatingSubU64(a, b uint64) uint64 {
	if a > b {
		return a - b
	}
	return 0
}

func saturatingSubDuration(a, b time.Duration) time.Duration {
	if a > b {
		return a - b
	}
	return 0
}
