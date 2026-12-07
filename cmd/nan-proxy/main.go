// Command nan-proxy serves the nan provider through the limits its gate
// declares. It reads the artifact the platform renders from its manifest and
// refuses to start without an enforcing gate: this process is only useful as a
// meter, so serving unmetered traffic would be a silent lie.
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
	"strconv"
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
	sweepInterval   = 10 * time.Minute
	sweepMaxIdle    = time.Hour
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
	listen := flags.String("listen", defaultListen, "loopback address to serve on")
	provider := flags.String("provider", defaultProvider, "upstream provider id to meter")
	upstreamOverride := flags.String("upstream", "", "override the upstream base URL the gate's provider declares")
	if err := flags.Parse(args); err != nil {
		return err
	}
	if *gatesPath == "" {
		return errors.New("--gates is required: the limits come from the platform manifest, never from a default")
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
		usageLog, err = telemetry.Open(path, usageLogMaxBytes())
		if err != nil {
			return fmt.Errorf("usage log %q is not writable: %w", path, err)
		}
		defer usageLog.Close()
	}

	service, err := relay.New(relay.Config{Gate: gate, Upstream: target, Usage: usageLog, Budget: imageBudget})
	if err != nil {
		return err
	}

	mux := http.NewServeMux()
	mux.Handle("/v1/", service)
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"ok":true}`+"\n")
	})
	mux.HandleFunc("/metrics", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; version=0.0.4")
		fmt.Fprintf(w, "nan_proxy_requests_total %d\n", service.Metrics.Requests.Load())
		fmt.Fprintf(w, "nan_proxy_rejected_concurrency_total %d\n", service.Metrics.RejectedBusy.Load())
		fmt.Fprintf(w, "nan_proxy_rejected_rate_total %d\n", service.Metrics.RejectedRate.Load())
		fmt.Fprintf(w, "nan_proxy_rejected_budget_total %d\n", service.Metrics.RejectedBudget.Load())
		fmt.Fprintf(w, "nan_proxy_upstream_failures_total %d\n", service.Metrics.UpstreamFails.Load())
	})

	// State the configuration before binding: an operator reading a failed start
	// needs to know which gate and which numbers were in force.
	fmt.Fprintf(stdout, "nan-proxy: %s → %s under gate %s (%s)\n", *listen, target.Host, gate.ID, describeLimits(gate.Limits))
	fmt.Fprintf(stdout, "nan-proxy: image budget %d images/month, %d credits/day, state %s\n", limits.ImagesPerMonth, limits.CreditsPerDay, statePath)
	fmt.Fprintf(stdout, "nan-proxy: %s\n", sweepLine())

	server := &http.Server{Addr: *listen, Handler: mux, ReadHeaderTimeout: 10 * time.Second}
	listener, err := net.Listen("tcp", *listen)
	if err != nil {
		return fmt.Errorf("listen on %s: %w", *listen, err)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	go sweep(service)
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

func sweepLine() string {
	return fmt.Sprintf("sweeping idle callers every %s (max idle %s)", sweepInterval, sweepMaxIdle)
}

// sweep bounds the relay's own memory: one bucket per distinct caller, evicted
// when it goes quiet. It is the same lifecycle the collector's limiter uses.
func sweep(service *relay.Server) {
	ticker := time.NewTicker(sweepInterval)
	defer ticker.Stop()
	for range ticker.C {
		service.Sweep(sweepMaxIdle)
	}
}

// usageLogMaxBytes reads the optional cap on the usage log. Zero means the
// package default: rotation keeps a quiet month from filling the disk, and the
// cap is a size, never a loss of the record being written.
func usageLogMaxBytes() int64 {
	value := os.Getenv("NAN_PROXY_USAGE_LOG_MAX_BYTES")
	if value == "" {
		return 0
	}
	bytes, err := strconv.ParseInt(value, 10, 64)
	if err != nil || bytes <= 0 {
		return 0
	}
	return bytes
}
