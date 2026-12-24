package relay

// The telemetry-failure contract (ODD nan-failure-observability T3, spec S1):
// a usage-log write failure and a usage-log rotation failure are counted and
// warned, never swallowed. Two facts, two counters on /metrics:
//
//   - nan_proxy_usage_write_failures_total: one per usage record the log could
//     not append — the refusal record and the deferred forwarded-request
//     record alike — each moving the counter and logging exactly one
//     `usage log write failed` warn line carrying the correlation fields that
//     apply (request_id, model, caller, path) and a cause that never carries a
//     record body or a credential;
//   - nan_proxy_usage_rotation_failures_total: the rotations the logger could
//     not complete, counted by the delta observed — a rotation failure is a
//     process-level fact, warned once when it changes and never once per
//     request, with no request fields on its line.
//
// A healthy log moves neither counter and logs nothing. These tests plant a
// credential and a body marker in the request and pin that no planted byte
// ever travels a line (the same guarantee the T1 failure lines carry).

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/gates"
	"github.com/Javi3Code/nan-proxy/internal/telemetry"
)

// usageFailureLog stands in for the usage log: its Write can fail like a disk
// that is full or a descriptor that is closed, and its RotationFailures can
// move the way the real logger's does when it cannot complete a rotation. It
// is the seam that pins the failure path without touching a real log's state.
type usageFailureLog struct {
	mu sync.Mutex
	// writeErr is returned by every Write when set; nil keeps the log healthy.
	writeErr error
	// failFromWrite bounds the failure to writes at or after this number
	// (0 = every write): the refusal test fails only the refusal record, so the
	// refusal record path is pinned on its own.
	failFromWrite int
	// rotateOnFirstWrite makes the first Write move RotationFailures by one,
	// the fact the real logger reports after a rotation it could not complete.
	rotateOnFirstWrite bool
	rotationFailures   atomic.Int64
	writes             int
}

func (f *usageFailureLog) Write(record telemetry.Record) error {
	f.mu.Lock()
	f.writes++
	first := f.writes == 1
	f.mu.Unlock()
	if first && f.rotateOnFirstWrite {
		f.rotationFailures.Add(1)
	}
	if f.writeErr != nil && f.failFromWrite > 0 && f.writes < f.failFromWrite {
		return nil
	}
	return f.writeErr
}

func (f *usageFailureLog) RotationFailures() int64 {
	return f.rotationFailures.Load()
}

// usageFailureServer builds a relay over the given upstream and usage log,
// collecting its warn lines.
func usageFailureServer(t *testing.T, upstream *httptest.Server, usage UsageLog, limits gates.Limits) (*Server, *warnCollector) {
	t.Helper()
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	warns := &warnCollector{}
	server, err := New(Config{
		Gate:      enforcing(limits),
		Upstream:  target,
		Transport: upstream.Client().Transport,
		Usage:     usage,
		Budget:    testGuard(t),
		Warn:      warns.warn,
	})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}
	return server, warns
}

// usageFailureRequest sends one chat request carrying the planted credential
// and body marker, with a stable correlation id.
func usageFailureRequest(server *Server) *httptest.ResponseRecorder {
	body := `{"model":"glm5.3","messages":[{"role":"user","content":"` + failureLogBodyMarker + `"}]}`
	request := httptest.NewRequest(http.MethodPost, "/v1/chat/completions", strings.NewReader(body))
	request.Header.Set("Authorization", failureLogCredential)
	request.Header.Set("X-Request-Id", "usage-failure-req-1")
	response := httptest.NewRecorder()
	server.ServeHTTP(response, request)
	return response
}

// okUpstream answers every request with a plain JSON body.
func okUpstream() *httptest.Server {
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"choices":[{"message":{"content":"ok"}}]}`))
	}))
}

// TestUsageWriteFailureMovesCounterAndWarnsPerRecord: a usage writer that
// fails moves nan_proxy_usage_write_failures_total once per failed record and
// emits exactly one warn line per failed record, carrying the correlation
// fields that apply and a cause that leaks no body and no credential.
func TestUsageWriteFailureMovesCounterAndWarnsPerRecord(t *testing.T) {
	upstream := okUpstream()
	defer upstream.Close()

	usage := &usageFailureLog{writeErr: errors.New("write usage.jsonl: disk full")}
	server, warns := usageFailureServer(t, upstream, usage, gates.Limits{})

	for range 2 {
		if response := usageFailureRequest(server); response.Code != http.StatusOK {
			t.Fatalf("status = %d, want 200", response.Code)
		}
	}

	if got := server.Metrics.UsageWriteFailures.Load(); got != 2 {
		t.Fatalf("nan_proxy_usage_write_failures_total = %d, want 2 (one per failed record)", got)
	}
	if got := server.Metrics.UsageRotationFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_rotation_failures_total = %d, want 0 (the writer failed, not the rotation)", got)
	}
	lines := warns.collected()
	if len(lines) != 2 {
		t.Fatalf("got %d warn lines, want exactly one per failed record: %v", len(lines), lines)
	}
	for _, line := range lines {
		event, fields := warnLineFields(t, line)
		if event != "usage log write failed" {
			t.Fatalf("event = %q, want %q", event, "usage log write failed")
		}
		if fields["request_id"] != "usage-failure-req-1" {
			t.Fatalf("the line lost its request_id: %q", line)
		}
		if fields["model"] != "glm5.3" {
			t.Fatalf("the line lost its model: %q", line)
		}
		if fields["caller"] == "" {
			t.Fatalf("the line lost its caller: %q", line)
		}
		if fields["path"] != "/v1/chat/completions" {
			t.Fatalf("the line lost its path: %q", line)
		}
		if fields["cause"] == "" {
			t.Fatalf("the line carries no cause: %q", line)
		}
		requireNoPlantedSecrets(t, line)
	}
}

// TestUsageWriteFailureWarnsOnRefusalRecord: the refusal record goes through
// the same path — a failing writer moves the counter and warns once for the
// refused request, with the correlation fields a refusal carries.
func TestUsageWriteFailureWarnsOnRefusalRecord(t *testing.T) {
	upstream := okUpstream()
	defer upstream.Close()

	one := 1
	usage := &usageFailureLog{writeErr: errors.New("usage log: read-only file system"), failFromWrite: 2}
	server, warns := usageFailureServer(t, upstream, usage, gates.Limits{RequestsPerMinute: &one, QueueWaitMs: ptr(0)})

	if response := usageFailureRequest(server); response.Code != http.StatusOK {
		t.Fatalf("the first request must be admitted, got %d", response.Code)
	}
	if response := usageFailureRequest(server); response.Code != http.StatusTooManyRequests {
		t.Fatalf("the second request must be rate-refused, got %d", response.Code)
	}

	// Only the refusal record fails: the admitted request's forwarded record
	// landed, so the counter and the line belong to the refusal record alone.
	if got := server.Metrics.UsageWriteFailures.Load(); got != 1 {
		t.Fatalf("nan_proxy_usage_write_failures_total = %d, want 1 (the refusal record)", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("got %d warn lines, want exactly one for the failed refusal record: %v", len(lines), lines)
	}
	event, fields := warnLineFields(t, lines[0])
	if event != "usage log write failed" {
		t.Fatalf("event = %q, want %q", event, "usage log write failed")
	}
	if fields["request_id"] != "usage-failure-req-1" || fields["caller"] == "" || fields["path"] != "/v1/chat/completions" {
		t.Fatalf("the refusal line lost its correlation fields: %q", lines[0])
	}
	if fields["cause"] == "" {
		t.Fatalf("the line carries no cause: %q", lines[0])
	}
	requireNoPlantedSecrets(t, lines[0])
}

// TestRotationFailureCountedAndWarnedOnceNotPerRequest: a rotation failure the
// logger absorbs moves nan_proxy_usage_rotation_failures_total by the delta
// observed and warns once — a process-level line with no request fields — no
// matter how many requests follow it.
func TestRotationFailureCountedAndWarnedOnceNotPerRequest(t *testing.T) {
	upstream := okUpstream()
	defer upstream.Close()

	usage := &usageFailureLog{rotateOnFirstWrite: true}
	server, warns := usageFailureServer(t, upstream, usage, gates.Limits{})

	for range 3 {
		if response := usageFailureRequest(server); response.Code != http.StatusOK {
			t.Fatalf("status = %d, want 200", response.Code)
		}
	}

	if got := server.Metrics.UsageRotationFailures.Load(); got != 1 {
		t.Fatalf("nan_proxy_usage_rotation_failures_total = %d, want 1 (the delta observed once)", got)
	}
	if got := server.Metrics.UsageWriteFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_write_failures_total = %d, want 0 (the records landed)", got)
	}
	lines := warns.collected()
	if len(lines) != 1 {
		t.Fatalf("got %d warn lines, want exactly one for the rotation failure, not one per request: %v", len(lines), lines)
	}
	event, fields := warnLineFields(t, lines[0])
	if event != "usage log rotation failed" {
		t.Fatalf("event = %q, want %q", event, "usage log rotation failed")
	}
	if _, present := fields["request_id"]; present {
		t.Fatalf("the rotation failure is process-level and must carry no request fields: %q", lines[0])
	}
	if fields["rotation_failures_total"] != "1" {
		t.Fatalf("rotation_failures_total = %q, want 1", fields["rotation_failures_total"])
	}
	requireNoPlantedSecrets(t, lines[0])
}

// TestUnsetUsageLogRecordsNothingCountsNothing: a relay built without a
// usage log — the telemetry-off construction — serves normally and moves
// neither usage counter nor a warn line: no record is built and nothing is
// captured for a log that does not exist.
func TestUnsetUsageLogRecordsNothingCountsNothing(t *testing.T) {
	upstream := okUpstream()
	defer upstream.Close()

	server, warns := usageFailureServer(t, upstream, nil, gates.Limits{})
	response := usageFailureRequest(server)
	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}
	if !strings.Contains(response.Body.String(), "ok") {
		t.Fatalf("the forwarded answer did not reach the caller: %q", response.Body.String())
	}
	if got := server.Metrics.UsageWriteFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_write_failures_total = %d, want 0 (no log, no writes)", got)
	}
	if got := server.Metrics.UsageRotationFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_rotation_failures_total = %d, want 0 (no log, no rotation)", got)
	}
	if count := warns.count(); count != 0 {
		t.Fatalf("a telemetry-off relay logged %d warn lines, want none: %v", count, warns.collected())
	}
}

// TestTypedNilUsageLogIsNormalizedToTheNoOp: a nil *telemetry.Logger assigned
// to the Usage interface reads as "set" to a plain nil check — the typed-nil
// trap (advisory R2-usage-interface-typed-nil). The relay normalizes it to
// its no-op at construction: the request is served normally, capture stays
// off, and neither counter moves — a construction site that forgets a guard
// can neither enable capture nor panic.
func TestTypedNilUsageLogIsNormalizedToTheNoOp(t *testing.T) {
	upstream := okUpstream()
	defer upstream.Close()

	var logger *telemetry.Logger // typed nil: the maintenance trap
	server, warns := usageFailureServer(t, upstream, logger, gates.Limits{})
	response := usageFailureRequest(server)
	if response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}
	if !strings.Contains(response.Body.String(), "ok") {
		t.Fatalf("the forwarded answer did not reach the caller: %q", response.Body.String())
	}
	if got := server.Metrics.UsageWriteFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_write_failures_total = %d, want 0 (the typed nil records nothing)", got)
	}
	if got := server.Metrics.UsageRotationFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_rotation_failures_total = %d, want 0 (the typed nil observes no rotation)", got)
	}
	if count := warns.count(); count != 0 {
		t.Fatalf("a typed-nil log logged %d warn lines, want none: %v", count, warns.collected())
	}
}

// TestHealthyUsageLogMovesNoCounterAndLogsNothing: a healthy writer — the real
// telemetry.Logger on a real file — keeps both counters at zero, logs nothing
// and records the request once. It also pins that *telemetry.Logger satisfies
// the UsageLog surface the relay drives.
func TestHealthyUsageLogMovesNoCounterAndLogsNothing(t *testing.T) {
	upstream := okUpstream()
	defer upstream.Close()

	path := filepath.Join(t.TempDir(), "usage.jsonl")
	logger, err := telemetry.Open(path, telemetry.DefaultMaxBytes)
	if err != nil {
		t.Fatalf("open failed: %v", err)
	}
	defer logger.Close()

	server, warns := usageFailureServer(t, upstream, logger, gates.Limits{})
	if response := usageFailureRequest(server); response.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200", response.Code)
	}

	if got := server.Metrics.UsageWriteFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_write_failures_total = %d, want 0 on a healthy log", got)
	}
	if got := server.Metrics.UsageRotationFailures.Load(); got != 0 {
		t.Fatalf("nan_proxy_usage_rotation_failures_total = %d, want 0 on a healthy log", got)
	}
	if count := warns.count(); count != 0 {
		t.Fatalf("a healthy log logged %d warn lines, want none: %v", count, warns.collected())
	}
	records := readLog(t, path)
	if len(records) != 1 {
		t.Fatalf("got %d records, want exactly 1", len(records))
	}
}
