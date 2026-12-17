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
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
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
	// (the default) records nothing and changes no behaviour.
	var usageLog *telemetry.Logger
	if path := os.Getenv("NAN_PROXY_USAGE_LOG"); path != "" {
		maxBytes, err := usageLogMaxBytes()
		if err != nil {
			return err
		}
		usageLog, err = telemetry.Open(path, maxBytes)
		if err != nil {
			return fmt.Errorf("usage log %q is not writable: %w", path, err)
		}
		defer usageLog.Close()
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

	// The retry path and the two upstream timeouts are opt-in: unset keeps
	// today's one-attempt, unbounded behaviour. A value that is set but
	// unreadable stops the process, like every other stated limit.
	retries, err := nonNegativeEnv("NAN_PROXY_RETRIES", 0)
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

	service, err := relay.New(relay.Config{
		Gate:                  gate,
		Upstream:              target,
		Usage:                 usageLog,
		Budget:                imageBudget,
		Retry:                 relay.Retry{MaxRetries: retries},
		ResponseHeaderTimeout: responseHeaderTimeout,
		RequestTimeout:        requestTimeout,
	})
	if err != nil {
		return err
	}

	mux := serveMux(service, operatorContext{gate: gate, budget: limits})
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
	fmt.Fprintf(stdout, "nan-proxy: retries per request %d (0 disables), response-header-timeout %s, request-timeout %s\n", retries, durationOrUnset(responseHeaderTimeout), durationOrUnset(requestTimeout))
	fmt.Fprintf(stdout, "nan-proxy: %s\n", sweepLine(sweepInterval, sweepMaxIdle))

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
		mux.Handle(prefix, service)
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
	perModel := any(nil)
	if len(limits.MaxConcurrentPerModel) > 0 {
		perModel = limits.MaxConcurrentPerModel
	}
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
			"maxConcurrentPerModel": perModel,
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
		fmt.Fprintf(w, "nan_proxy_stream_interrupted_total %d\n", service.Metrics.StreamInterrupted.Load())
		// A client departure is not upstream distress: it moves its own
		// counter and never nan_proxy_stream_interrupted_total.
		fmt.Fprintf(w, "nan_proxy_stream_client_left_total %d\n", service.Metrics.StreamClientLeft.Load())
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
	if !samePerModel(before.MaxConcurrentPerModel, after.MaxConcurrentPerModel) {
		changes = append(changes, fmt.Sprintf("maxConcurrentPerModel %s -> %s", describePerModel(before.MaxConcurrentPerModel), describePerModel(after.MaxConcurrentPerModel)))
	}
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

func samePerModel(a, b map[string]int) bool {
	if len(a) != len(b) {
		return false
	}
	for model, value := range a {
		other, ok := b[model]
		if !ok || other != value {
			return false
		}
	}
	return true
}

func describePerModel(perModel map[string]int) string {
	if len(perModel) == 0 {
		return "{}"
	}
	// Sort explicitly so the diff line is deterministic even before encoding.
	models := make([]string, 0, len(perModel))
	for model := range perModel {
		models = append(models, model)
	}
	sort.Strings(models)
	parts := make([]string, 0, len(models))
	for _, model := range models {
		parts = append(parts, fmt.Sprintf("%q:%d", model, perModel[model]))
	}
	return "{" + strings.Join(parts, ",") + "}"
}

// withLimitsOverride resolves the numbers in force. An empty path leaves the
// gate untouched, which is what keeps a relay started exactly as before
// behaving exactly as before. A supplied file goes through the same validation a
// rendered gate gets and is merged field by field: a field the override states
// wins, a field it omits keeps what the gate declared — including
// maxConcurrentPerModel, whose explicit {} is the only way to clear it.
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
	if len(limits.MaxConcurrentPerModel) > 0 {
		// json.Marshal sorts map keys, so the startup line stays deterministic.
		encoded, _ := json.Marshal(limits.MaxConcurrentPerModel)
		parts = append(parts, "maxConcurrentPerModel "+string(encoded))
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
