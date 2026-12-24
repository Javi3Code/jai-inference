// Package metricsstate persists the relay's /metrics counters so they are
// readable across restarts instead of per-process.
//
// It exists because a relay that restarts loses every counter it ever moved:
// an operator watching "yesterday and today" in /metrics sees only today. The
// package writes the counters to one file that is replaced atomically — a
// reader either sees the previous snapshot or the current one, never a
// half-written record — and reads it back tolerantly: a missing file is a
// clean first start, and a damaged file never blocks startup. Losing a counter
// is acceptable here (the usage log and the gates still carry the truth); a
// relay that refuses to start over a bad metrics file is not.
//
// The state-file discipline is the image budget's: the directory is created
// when needed, the write is a temp file in the same directory plus a rename,
// and the file is private (0600). The difference is the failure direction —
// the budget treats an unreadable file as a startup error because losing a
// spent count would hand a budget back, while this package treats one as a
// warning and starts at zero because the counters are telemetry, not a
// ceiling.
package metricsstate

import (
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"sync"
	"time"
)

// SchemaTag is the snapshot's schema tag: a file whose schema is anything else
// is not this package's snapshot, and loading it would seed counters the
// relay never wrote. A wrong-schema file is reported and starts at zero, never
// silently trusted.
const SchemaTag = "nan-proxy.metrics/v1"

// Snapshot is what the store persists: the schema tag, when the file was
// written, the instant the counters started covering (the window start), and
// the counter name→value map under the exact names /metrics exposes. It is
// also the file's shape, so anyone can read the counters.
type Snapshot struct {
	Schema        string           `json:"schema"`
	SavedAt       time.Time        `json:"saved_at"`
	CountersSince *time.Time       `json:"counters_since,omitempty"`
	Counters      map[string]int64 `json:"counters"`
}

// Load reads the snapshot at path, tolerantly. A missing file is a clean first
// start: zeroed counters and no warning. A file that exists but cannot be
// read, cannot be parsed, or carries the wrong schema returns zeroed counters
// and reports exactly one warning naming the path and the cause — the caller
// starts at zero and keeps serving. Load never returns an error: a damaged
// metrics file must never block startup. The warn channel is optional; a nil
// channel simply reports nothing.
func Load(path string, warn func(format string, args ...any)) Snapshot {
	raw, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return Snapshot{}
		}
		warnf(warn, "nan-proxy: metrics state %s is not readable: %v; starting the counters at zero", path, err)
		return Snapshot{}
	}
	var snapshot Snapshot
	if err := json.Unmarshal(raw, &snapshot); err != nil {
		warnf(warn, "nan-proxy: metrics state %s is not readable: %v; starting the counters at zero", path, err)
		return Snapshot{}
	}
	if snapshot.Schema != SchemaTag {
		warnf(warn, "nan-proxy: metrics state %s carries the schema %q, want %q; starting the counters at zero", path, snapshot.Schema, SchemaTag)
		return Snapshot{}
	}
	return snapshot
}

// warnf reports one warning through the caller's channel, or nothing when the
// caller named no channel.
func warnf(warn func(format string, args ...any), format string, args ...any) {
	if warn != nil {
		warn(format, args...)
	}
}

// Store persists the counters to one file. It is safe for concurrent use: the
// change check and the write happen under one lock, so two savers cannot both
// rewrite the same snapshot.
type Store struct {
	path string
	mu   sync.Mutex
	// last is the counters as of the last successful save, and saved reports
	// whether any save succeeded — the baseline the "only when a counter
	// changed" check compares against.
	last  map[string]int64
	saved bool
}

// Open prepares the store at path: it creates the state directory when needed
// and probes that the file can be written, so an unusable path is reported
// before the relay serves instead of failing every save behind it. The error
// names the path and the cause; the caller degrades to per-process counters
// with a warning, never a crash loop.
func Open(path string) (*Store, error) {
	if path == "" {
		return nil, errors.New("metrics state needs a file path")
	}
	// The target must be able to be a snapshot file: an existing directory (or
	// other non-regular shape) fails every save on the rename — refuse it here.
	if info, err := os.Stat(path); err == nil {
		if !info.Mode().IsRegular() {
			return nil, fmt.Errorf("metrics state %q: must be a regular file, not %s", path, info.Mode().String())
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, fmt.Errorf("metrics state %q: %w", path, err)
	}
	dir := filepath.Dir(path)
	if dir != "." && dir != "" {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return nil, fmt.Errorf("metrics state directory %q: %w", dir, err)
		}
	}
	// The probe is the writability check: a directory that exists but cannot be
	// written (a read-only mount, a path under a file) passes MkdirAll and only
	// a real create exposes it. The probe file is removed again — it proves the
	// write, it is not the write.
	probe, err := os.CreateTemp(dir, ".metrics-probe-*")
	if err != nil {
		return nil, fmt.Errorf("metrics state %q: %w", path, err)
	}
	probeName := probe.Name()
	_ = probe.Close()
	_ = os.Remove(probeName)
	return &Store{path: path}, nil
}

// Path reports the file the store writes.
func (s *Store) Path() string {
	return s.path
}

// SaveIfChanged persists counters and the window start when a counter changed
// since the last successful save — a quiet process writes nothing. The first
// save always writes, establishing the baseline. A failed save reports its
// cause and leaves the baseline untouched, so the next attempt retries the same
// counters instead of losing them.
func (s *Store) SaveIfChanged(counters map[string]int64, since time.Time) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.saved && maps.Equal(s.last, counters) {
		return false, nil
	}
	snapshot := Snapshot{
		Schema:        SchemaTag,
		SavedAt:       time.Now(),
		CountersSince: &since,
		Counters:      maps.Clone(counters),
	}
	if err := s.write(snapshot); err != nil {
		return false, err
	}
	s.last = maps.Clone(counters)
	s.saved = true
	return true, nil
}

// write is the atomic step, the image budget's discipline: a temp file in the
// same directory, written, synced, closed, then renamed into place. The rename
// replaces the directory entry in one step, so a concurrent reader opens either
// the previous file or the new one, and a crash leaves the previous snapshot
// rather than a truncated record. Every failure removes the temp file and
// reports the cause; the file is 0600, the temp file's own mode.
func (s *Store) write(snapshot Snapshot) error {
	dir := filepath.Dir(s.path)
	if dir != "." && dir != "" {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return fmt.Errorf("metrics state directory %q: %w", dir, err)
		}
	}
	payload, err := json.Marshal(snapshot)
	if err != nil {
		return err
	}
	payload = append(payload, '\n')

	temp, err := os.CreateTemp(dir, ".metrics-*.json")
	if err != nil {
		return fmt.Errorf("metrics state %q: %w", s.path, err)
	}
	name := temp.Name()
	if _, err := temp.Write(payload); err != nil {
		temp.Close()
		os.Remove(name)
		return fmt.Errorf("metrics state %q: %w", s.path, err)
	}
	if err := temp.Sync(); err != nil {
		temp.Close()
		os.Remove(name)
		return fmt.Errorf("metrics state %q: %w", s.path, err)
	}
	if err := temp.Close(); err != nil {
		os.Remove(name)
		return fmt.Errorf("metrics state %q: %w", s.path, err)
	}
	if err := os.Rename(name, s.path); err != nil {
		os.Remove(name)
		return fmt.Errorf("metrics state %q: %w", s.path, err)
	}
	return nil
}
