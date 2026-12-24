package metricsstate

import (
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// warnCollector is the warning channel a test hands to Load: it captures every
// line so a test can pin that a damaged file is reported once — with its path
// and its cause — instead of blocking startup.
type warnCollector struct {
	lines []string
}

func (c *warnCollector) warn(format string, args ...any) {
	c.lines = append(c.lines, fmt.Sprintf(format, args...))
}

// TestSnapshotRoundTrips is the contract the whole feature rests on (T3 a): a
// snapshot saved by one process loads byte-for-byte in the next — the schema
// tag, the window start and every counter value exact — so the counters are
// readable across restarts instead of per-process.
func TestSnapshotRoundTrips(t *testing.T) {
	path := filepath.Join(t.TempDir(), "metrics.json")
	store, err := Open(path)
	if err != nil {
		t.Fatalf("open the store: %v", err)
	}
	if store.Path() != path {
		t.Fatalf("the store must report its path %q, got %q", path, store.Path())
	}

	since := time.Date(2026, 12, 24, 19, 47, 0, 0, time.UTC)
	counters := map[string]int64{
		"nan_proxy_requests_total":                     42,
		"nan_proxy_rejected_concurrency_total":         3,
		"nan_proxy_metrics_state_write_failures_total": 1,
	}
	saved, err := store.SaveIfChanged(counters, since)
	if err != nil {
		t.Fatalf("save: %v", err)
	}
	if !saved {
		t.Fatal("the first save must write the snapshot")
	}

	// The state file is private: 0600, the same discipline the budget state and
	// the usage log follow.
	info, err := os.Stat(path)
	if err != nil {
		t.Fatalf("stat the state file: %v", err)
	}
	if mode := info.Mode().Perm(); mode != 0o600 {
		t.Fatalf("the state file must be mode 0600, got %o", mode)
	}

	warns := &warnCollector{}
	snapshot := Load(path, warns.warn)
	if len(warns.lines) != 0 {
		t.Fatalf("a valid file must load without a warning, got %v", warns.lines)
	}
	if snapshot.Schema != SchemaTag {
		t.Fatalf("schema = %q, want %q", snapshot.Schema, SchemaTag)
	}
	if !reflect.DeepEqual(snapshot.Counters, counters) {
		t.Fatalf("counters = %v, want %v", snapshot.Counters, counters)
	}
	if snapshot.CountersSince == nil || !snapshot.CountersSince.Equal(since) {
		t.Fatalf("counters_since = %v, want %v", snapshot.CountersSince, since)
	}
	if snapshot.SavedAt.IsZero() {
		t.Fatal("saved_at must be stamped")
	}
}

// TestLoadToleratesDamagedFiles is the tolerance rule (T3 b): a corrupt,
// truncated or wrong-schema file never blocks startup — it loads as zeroed
// counters and reports exactly one warning naming the path and the cause.
func TestLoadToleratesDamagedFiles(t *testing.T) {
	cases := []struct {
		name string
		body string
		want string
	}{
		{"corrupt json", `{"schema":`, "is not readable"},
		{"truncated counters", `{"schema":"nan-proxy.metrics/v1","counters":`, "is not readable"},
		{"not json at all", `not json`, "is not readable"},
		{
			"wrong schema",
			`{"schema":"nan-proxy.metrics/v0","counters":{"nan_proxy_requests_total":5}}`,
			"nan-proxy.metrics/v0",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "metrics.json")
			if err := os.WriteFile(path, []byte(tc.body), 0o600); err != nil {
				t.Fatalf("write the fixture: %v", err)
			}
			warns := &warnCollector{}
			snapshot := Load(path, warns.warn)
			if len(snapshot.Counters) != 0 {
				t.Fatalf("a damaged file must load as zeroed counters, got %v", snapshot.Counters)
			}
			if snapshot.CountersSince != nil {
				t.Fatalf("a damaged file must not keep a window start, got %v", *snapshot.CountersSince)
			}
			if len(warns.lines) != 1 {
				t.Fatalf("exactly one warning must be reported, got %d: %v", len(warns.lines), warns.lines)
			}
			if !strings.Contains(warns.lines[0], path) {
				t.Fatalf("the warning must name the path %q, got %q", path, warns.lines[0])
			}
			if !strings.Contains(warns.lines[0], tc.want) {
				t.Fatalf("the warning must name the cause (%q), got %q", tc.want, warns.lines[0])
			}
		})
	}
}

// TestLoadMissingFileIsACleanStart is the first-start rule (T3 c): a missing
// file is not a failure — it is a clean zero start, with no warning at all.
func TestLoadMissingFileIsACleanStart(t *testing.T) {
	path := filepath.Join(t.TempDir(), "metrics.json")
	warns := &warnCollector{}
	snapshot := Load(path, warns.warn)
	if len(snapshot.Counters) != 0 {
		t.Fatalf("a missing file must load as zeroed counters, got %v", snapshot.Counters)
	}
	if snapshot.CountersSince != nil {
		t.Fatalf("a missing file must not keep a window start, got %v", *snapshot.CountersSince)
	}
	if len(warns.lines) != 0 {
		t.Fatalf("a missing file is a clean first start: no warning, got %v", warns.lines)
	}
}

// TestOpenRejectsAnUnusablePath: a path whose directory cannot be created is
// reported, never handed back as a store that could never write — the caller
// degrades to per-process counters with a warning instead of a crash loop.
func TestOpenRejectsAnUnusablePath(t *testing.T) {
	blocker := filepath.Join(t.TempDir(), "blocker")
	if err := os.WriteFile(blocker, []byte("x"), 0o600); err != nil {
		t.Fatalf("write the blocker: %v", err)
	}
	path := filepath.Join(blocker, "metrics.json")
	if _, err := Open(path); err == nil {
		t.Fatal("Open must refuse a path whose directory cannot be created")
	}
}

// TestOpenRejectsANonRegularTarget: a path that already is a directory (or any
// other non-regular shape) can never hold a snapshot — Open must refuse it at
// startup, leaving the target untouched, so the caller degrades with one warning.
func TestOpenRejectsANonRegularTarget(t *testing.T) {
	path := filepath.Join(t.TempDir(), "metrics.json")
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatalf("make the target a directory: %v", err)
	}
	store, err := Open(path)
	if err == nil {
		t.Fatalf("Open must refuse a path that is an existing directory, got store %v", store)
	}
	if !strings.Contains(err.Error(), path) {
		t.Fatalf("the error must name the path %q, got %q", path, err)
	}
	if entries, err := os.ReadDir(path); err != nil || len(entries) != 0 {
		t.Fatalf("the rejected directory must be left untouched, got %v (err %v)", entries, err)
	}
}

// TestOpenAcceptsAWritablePath: a usable path gets a store that reports its own
// path, with the state directory created when needed.
func TestOpenAcceptsAWritablePath(t *testing.T) {
	path := filepath.Join(t.TempDir(), "nested", "metrics.json")
	store, err := Open(path)
	if err != nil {
		t.Fatalf("Open must create the state directory: %v", err)
	}
	if store.Path() != path {
		t.Fatalf("the store must report its path %q, got %q", path, store.Path())
	}
}

// TestSaveIfChangedWritesOnlyWhenACounterChanged is the periodic-save rule
// (T3 item 4): a quiet process writes nothing — the snapshot is rewritten only
// when a counter moved since the last successful save.
func TestSaveIfChangedWritesOnlyWhenACounterChanged(t *testing.T) {
	path := filepath.Join(t.TempDir(), "metrics.json")
	store, err := Open(path)
	if err != nil {
		t.Fatalf("open the store: %v", err)
	}
	since := time.Now()
	counters := map[string]int64{"nan_proxy_requests_total": 1}

	if saved, err := store.SaveIfChanged(counters, since); err != nil || !saved {
		t.Fatalf("the first save must write: saved=%v err=%v", saved, err)
	}
	if saved, err := store.SaveIfChanged(counters, since); err != nil || saved {
		t.Fatalf("unchanged counters must not rewrite: saved=%v err=%v", saved, err)
	}
	counters["nan_proxy_requests_total"] = 2
	if saved, err := store.SaveIfChanged(counters, since); err != nil || !saved {
		t.Fatalf("a changed counter must rewrite: saved=%v err=%v", saved, err)
	}

	snapshot := Load(path, nil)
	if got := snapshot.Counters["nan_proxy_requests_total"]; got != 2 {
		t.Fatalf("the rewritten file must carry the new value, got %d", got)
	}
}

// TestSaveReportsAFailureInsteadOfSwallowingIt: a save that cannot land reports
// its cause — the pump turns that into one warning and one counter move, never
// a silent loss and never a blocked request.
func TestSaveReportsAFailureInsteadOfSwallowingIt(t *testing.T) {
	path := filepath.Join(t.TempDir(), "metrics.json")
	store, err := Open(path)
	if err != nil {
		t.Fatalf("open the store: %v", err)
	}
	// Make the destination a directory after the store opened: the atomic
	// rename can never land on a directory, so the save must report the cause.
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatalf("make the destination a directory: %v", err)
	}
	if _, err := store.SaveIfChanged(map[string]int64{"nan_proxy_requests_total": 1}, time.Now()); err == nil {
		t.Fatal("a save that cannot land must report its cause")
	}
}

// TestLoadWithoutAWarnChannelStillTolerates: the warning channel is optional —
// a caller with nowhere to report still gets the zeroed counters, never a panic.
func TestLoadWithoutAWarnChannelStillTolerates(t *testing.T) {
	path := filepath.Join(t.TempDir(), "metrics.json")
	if err := os.WriteFile(path, []byte(`{"schema":`), 0o600); err != nil {
		t.Fatalf("write the fixture: %v", err)
	}
	snapshot := Load(path, nil)
	if len(snapshot.Counters) != 0 {
		t.Fatalf("a damaged file must load as zeroed counters, got %v", snapshot.Counters)
	}
}
