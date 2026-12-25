package metricsstate

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"
)

// These tests cover the process-termination window the rest of the suite does
// not: a writer SIGKILLed between creating its temp file and renaming it into
// place. The existing tests pin the atomic discipline itself (a live reader
// never sees a half-written record) and the tolerance rules (damaged file,
// missing file); what was missing is proof that the on-disk state a crash
// actually leaves — the previous whole snapshot plus an abandoned temp file —
// recovers exactly per those documented rules, and that a real writer killed
// mid-save never tears the state file.
//
// The kill is real: a helper child process reproduces the writer's exact
// mid-write state (a temp file under the writer's own pattern, payload
// written, rename never reached) and is SIGKILLed while that state is on
// disk. Recovery is then exercised through the package's public API.

const killWriterPattern = ".metrics-*.json"

// buildHelper compiles a testdata helper binary into the test's temp dir.
func buildHelper(t *testing.T, pkg string) string {
	t.Helper()
	bin := filepath.Join(t.TempDir(), "helper")
	out, err := exec.Command("go", "build", "-o", bin, "./testdata/"+pkg).CombinedOutput()
	if err != nil {
		t.Fatalf("build the %s helper: %v\n%s", pkg, err, out)
	}
	return bin
}

// killMidWrite starts the killwriter helper as a child process, waits until
// the torn state file is on disk, SIGKILLs the child while it is blocked
// mid-write, and returns the name of the temp file the kill left behind.
func killMidWrite(t *testing.T, bin, dir, payload string) string {
	t.Helper()
	ready := filepath.Join(t.TempDir(), "ready")
	cmd := exec.Command(bin,
		"-dir", dir,
		"-pattern", killWriterPattern,
		"-payload", payload,
		"-ready", ready,
	)
	if err := cmd.Start(); err != nil {
		t.Fatalf("start the killwriter helper: %v", err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()

	// Wait for the helper to report the mid-write state on disk.
	deadline := time.Now().Add(15 * time.Second)
	for {
		if _, err := os.Stat(ready); err == nil {
			break
		}
		select {
		case err := <-done:
			t.Fatalf("the killwriter helper exited before reaching the mid-write window: %v", err)
		default:
		}
		if time.Now().After(deadline) {
			t.Fatal("the killwriter helper never reached the mid-write window")
		}
		time.Sleep(time.Millisecond)
	}

	// The kill: SIGKILL while the temp file exists and the rename never happens.
	if err := cmd.Process.Kill(); err != nil {
		t.Fatalf("SIGKILL the helper: %v", err)
	}
	if err := <-done; err == nil {
		t.Fatal("a SIGKILLed helper must not exit cleanly")
	}
	if code := cmd.ProcessState.ExitCode(); code != -1 {
		t.Fatalf("the helper must die by signal, got exit code %d", code)
	}

	// The abandoned temp file is the evidence the kill landed mid-write:
	// exactly one, under the writer's own pattern.
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatalf("read the state directory: %v", err)
	}
	var leftovers []string
	for _, entry := range entries {
		if matched, _ := filepath.Match(killWriterPattern, entry.Name()); matched {
			leftovers = append(leftovers, entry.Name())
		}
	}
	if len(leftovers) != 1 {
		t.Fatalf("the killed writer must leave exactly one %s temp file, got %v", killWriterPattern, leftovers)
	}
	return leftovers[0]
}

// snapshotPayload is the JSON the real writer would persist for the given
// counter value — the helper writes it (whole or torn) into a temp file.
func snapshotPayload(t *testing.T, requests int64) []byte {
	t.Helper()
	since := time.Date(2026, 12, 24, 19, 47, 0, 0, time.UTC)
	snapshot := Snapshot{
		Schema:        SchemaTag,
		SavedAt:       time.Date(2026, 12, 24, 19, 48, 0, 0, time.UTC),
		CountersSince: &since,
		Counters:      map[string]int64{"nan_proxy_requests_total": requests},
	}
	payload, err := json.Marshal(snapshot)
	if err != nil {
		t.Fatalf("marshal the snapshot payload: %v", err)
	}
	return append(payload, '\n')
}

// TestKillDuringWriteRecoversPerDocumentedSemantics is the process-termination
// clause of S4: a writer SIGKILLed mid-write leaves the previous whole
// snapshot plus an abandoned temp file, and the restart recovers exactly per
// the documented rules — the previous snapshot loads with no warning, a
// missing file is a clean start, and the abandoned temp file is never read as
// state, torn or whole.
func TestKillDuringWriteRecoversPerDocumentedSemantics(t *testing.T) {
	bin := buildHelper(t, "killwriter")

	cases := []struct {
		name string
		seed bool // a valid prior snapshot exists
		torn bool // the abandoned temp file is torn (true) or whole (false)
	}{
		{"torn write over a prior snapshot", true, true},
		{"torn write over no prior state", false, true},
		{"whole temp file killed before rename, prior snapshot", true, false},
		{"whole temp file killed before rename, no prior state", false, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			path := filepath.Join(dir, "metrics.json")
			if tc.seed {
				store, err := Open(path)
				if err != nil {
					t.Fatalf("open the store: %v", err)
				}
				since := time.Date(2026, 12, 24, 19, 47, 0, 0, time.UTC)
				if saved, err := store.SaveIfChanged(map[string]int64{"nan_proxy_requests_total": 42}, since); err != nil || !saved {
					t.Fatalf("seed the prior snapshot: saved=%v err=%v", saved, err)
				}
			}

			// The helper writes the payload the killed writer would have
			// renamed into place — torn (half a snapshot) or whole — and is
			// SIGKILLed before the rename.
			payload := snapshotPayload(t, 99)
			if tc.torn {
				payload = payload[:len(payload)/2]
			}
			killMidWrite(t, bin, dir, string(payload))

			// Recovery per the documented rules: the state file is whatever the
			// last completed save left — the abandoned temp file is never read.
			warns := &warnCollector{}
			snapshot := Load(path, warns.warn)
			if len(warns.lines) != 0 {
				t.Fatalf("a killed writer must not leave a damaged state file, got warning %v", warns.lines)
			}
			if tc.seed {
				if got := snapshot.Counters["nan_proxy_requests_total"]; got != 42 {
					t.Fatalf("the prior snapshot must survive the kill, got %d (want 42)", got)
				}
			} else {
				if len(snapshot.Counters) != 0 {
					t.Fatalf("a kill before the first save must leave a clean start, got %v", snapshot.Counters)
				}
				if _, err := os.Stat(path); !os.IsNotExist(err) {
					t.Fatalf("the state file must not exist before the first save, got err=%v", err)
				}
			}

			// The restart seeds normally: a new store saves and the new
			// snapshot loads, with the abandoned temp file still inert.
			store, err := Open(path)
			if err != nil {
				t.Fatalf("reopen the store after the kill: %v", err)
			}
			since := time.Date(2026, 12, 25, 8, 0, 0, 0, time.UTC)
			if saved, err := store.SaveIfChanged(map[string]int64{"nan_proxy_requests_total": 7}, since); err != nil || !saved {
				t.Fatalf("the restarted store must save: saved=%v err=%v", saved, err)
			}
			warns = &warnCollector{}
			snapshot = Load(path, warns.warn)
			if len(warns.lines) != 0 {
				t.Fatalf("the restarted save must load cleanly, got %v", warns.lines)
			}
			if got := snapshot.Counters["nan_proxy_requests_total"]; got != 7 {
				t.Fatalf("the restarted snapshot must carry the new value, got %d", got)
			}
		})
	}
}

// TestRealWriterKilledMidWriteNeverTearsTheStateFile exercises the real write
// path under a real kill: the helper persists snapshots through this package
// with a payload large enough that every save's temp-file window is wide, and
// the parent SIGKILLs it once that window is observed. No matter when the kill
// lands, the state file must be whole JSON — a crash is never accepted as
// corruption, and the restart recovers per the documented rules.
func TestRealWriterKilledMidWriteNeverTearsTheStateFile(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "metrics.json")
	bin := buildHelper(t, "realwriter")

	cmd := exec.Command(bin, "-path", path, "-counters", "100000")
	if err := cmd.Start(); err != nil {
		t.Fatalf("start the realwriter helper: %v", err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()

	// Wait until the real writer is inside a save: its temp file appears in the
	// state directory while the snapshot is being written.
	sawTemp := false
	deadline := time.Now().Add(60 * time.Second)
	for !sawTemp {
		entries, err := os.ReadDir(dir)
		if err != nil {
			t.Fatalf("read the state directory: %v", err)
		}
		for _, entry := range entries {
			if matched, _ := filepath.Match(killWriterPattern, entry.Name()); matched {
				sawTemp = true
				break
			}
		}
		if sawTemp {
			break
		}
		select {
		case err := <-done:
			t.Fatalf("the realwriter helper exited before exposing its temp-file window: %v", err)
		default:
		}
		if time.Now().After(deadline) {
			t.Fatal("the real writer never exposed its temp-file window — the kill window was not exercised")
		}
		time.Sleep(500 * time.Microsecond)
	}

	// The kill lands while the temp file exists.
	if err := cmd.Process.Kill(); err != nil {
		t.Fatalf("SIGKILL the real writer: %v", err)
	}
	if err := <-done; err == nil {
		t.Fatal("a SIGKILLed real writer must not exit cleanly")
	}

	// Recovery: the state file is whole JSON, never torn. A kill before the
	// first rename leaves no file — a clean start — and a kill after one leaves
	// the last completed snapshot; both load with no warning.
	warns := &warnCollector{}
	snapshot := Load(path, warns.warn)
	if len(warns.lines) != 0 {
		t.Fatalf("a killed real writer must never leave a torn state file, got %v", warns.lines)
	}
	if _, err := os.Stat(path); err == nil {
		if snapshot.Schema != SchemaTag || len(snapshot.Counters) == 0 {
			t.Fatalf("the state file must hold a whole snapshot, got %+v", snapshot)
		}
	}

	// The restart seeds normally.
	store, err := Open(path)
	if err != nil {
		t.Fatalf("reopen the store after the kill: %v", err)
	}
	since := time.Date(2026, 12, 25, 8, 0, 0, 0, time.UTC)
	if saved, err := store.SaveIfChanged(map[string]int64{"nan_proxy_requests_total": 1}, since); err != nil || !saved {
		t.Fatalf("the restarted store must save: saved=%v err=%v", saved, err)
	}
	warns = &warnCollector{}
	snapshot = Load(path, warns.warn)
	if len(warns.lines) != 0 || snapshot.Counters["nan_proxy_requests_total"] != 1 {
		t.Fatalf("the restarted snapshot must load cleanly, got %v / %+v", warns.lines, snapshot)
	}
}
