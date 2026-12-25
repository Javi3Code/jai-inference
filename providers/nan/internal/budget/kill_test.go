package budget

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
// never sees a half-written record, TestStateFileIsReplacedNeverTruncated) and
// the refusal rule (TestCorruptStateIsRefusedAtStartup); what was missing is
// proof that the on-disk state a crash actually leaves — the previous whole
// state plus an abandoned temp file — recovers exactly per those documented
// rules: the spent count survives, and the abandoned temp file is never read
// as state, torn or whole.
//
// The kill is real: a helper child process reproduces the writer's exact
// mid-write state (a temp file under the writer's own pattern, payload
// written, rename never reached) and is SIGKILLed while that state is on
// disk. Recovery is then exercised through the package's public API.
//
// Unlike the metrics counters, the budget payload is a fixed four-field
// record whose write window is microseconds, so a real-code kill cannot be
// timed deterministically here; the helper reproduces the window byte-for-byte
// instead, and the real writer's temp-plus-rename discipline is pinned by
// TestStateFileIsReplacedNeverTruncated.

const killWriterPattern = ".budget-*.json"

// buildKillWriter compiles the testdata helper into the test's temp dir.
func buildKillWriter(t *testing.T) string {
	t.Helper()
	bin := filepath.Join(t.TempDir(), "killwriter")
	out, err := exec.Command("go", "build", "-o", bin, "./testdata/killwriter").CombinedOutput()
	if err != nil {
		t.Fatalf("build the killwriter helper: %v\n%s", err, out)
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

// statePayload is the JSON the real writer would persist for the given spent
// counters — the helper writes it (whole or torn) into a temp file.
func statePayload(t *testing.T, images, credits int) []byte {
	t.Helper()
	payload, err := json.Marshal(State{
		Month:   "2026-12",
		Images:  images,
		Day:     "2026-12-07",
		Credits: credits,
	})
	if err != nil {
		t.Fatalf("marshal the state payload: %v", err)
	}
	return append(payload, '\n')
}

// TestKillDuringWriteRecoversPerDocumentedSemantics is the process-termination
// clause of S4 for the budget: a writer SIGKILLed mid-write leaves the
// previous whole state plus an abandoned temp file, and the restart recovers
// exactly per the documented rules — the spent count survives (a restart never
// refunds a spent month), a missing file is a clean start, and the abandoned
// temp file is never read as state, torn or whole.
func TestKillDuringWriteRecoversPerDocumentedSemantics(t *testing.T) {
	bin := buildKillWriter(t)
	now := at(2026, time.December, 7, 10)

	cases := []struct {
		name string
		seed bool // a valid prior state exists
		torn bool // the abandoned temp file is torn (true) or whole (false)
	}{
		{"torn write over a prior state", true, true},
		{"torn write over no prior state", false, true},
		{"whole temp file killed before rename, prior state", true, false},
		{"whole temp file killed before rename, no prior state", false, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			dir := t.TempDir()
			path := filepath.Join(dir, "budget.json")
			limits := Limits{ImagesPerMonth: 3, CreditsPerDay: 10}
			if tc.seed {
				guard, err := OpenWithClock(path, limits, (&clock{now: now}).Now)
				if err != nil {
					t.Fatalf("open the guard: %v", err)
				}
				if decision, err := guard.Admit(1); err != nil || !decision.Allowed {
					t.Fatalf("seed the prior state: %+v %v", decision, err)
				}
			}

			// The helper writes the payload the killed writer would have
			// renamed into place — torn (half a record) or whole — and is
			// SIGKILLed before the rename. The whole payload spends far more
			// than the seed, so accepting it would be visible.
			payload := statePayload(t, 99, 99)
			if tc.torn {
				payload = payload[:len(payload)/2]
			}
			killMidWrite(t, bin, dir, string(payload))

			// Recovery per the documented rules: the state file is whatever the
			// last completed save left — the abandoned temp file is never read.
			// A torn state file would be refused at startup (the refusal rule);
			// a crash must never produce one.
			guard, err := OpenWithClock(path, limits, (&clock{now: now}).Now)
			if err != nil {
				t.Fatalf("reopen the guard after the kill: %v", err)
			}
			if tc.seed {
				want := State{Month: "2026-12", Images: 1, Day: "2026-12-07", Credits: 1}
				if got := guard.Snapshot(); got != want {
					t.Fatalf("the prior state must survive the kill, got %+v, want %+v", got, want)
				}
			} else {
				if got := guard.Snapshot(); got != (State{}) {
					t.Fatalf("a kill before the first save must leave a clean start, got %+v", got)
				}
				if _, err := os.Stat(path); !os.IsNotExist(err) {
					t.Fatalf("the state file must not exist before the first save, got err=%v", err)
				}
			}

			// The restart seeds normally: the guard admits and persists, with
			// the abandoned temp file still inert.
			decision, err := guard.Admit(2)
			if err != nil || !decision.Allowed {
				t.Fatalf("the restarted guard must admit: %+v %v", decision, err)
			}
			want := State{Month: "2026-12", Images: 2, Day: "2026-12-07", Credits: 2}
			if tc.seed {
				want = State{Month: "2026-12", Images: 3, Day: "2026-12-07", Credits: 3}
			}
			if got := guard.Snapshot(); got != want {
				t.Fatalf("the restarted guard must count from the recovered state, got %+v, want %+v", got, want)
			}
			if got := readState(t, path); got != want {
				t.Fatalf("the restarted state must persist, got %+v, want %+v", got, want)
			}
		})
	}
}
