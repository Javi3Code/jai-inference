package budget

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// clock is a settable clock: a calendar rollover is a decision in a test, never
// a sleep.
type clock struct{ now time.Time }

func (c *clock) Now() time.Time  { return c.now }
func (c *clock) Set(t time.Time) { c.now = t }

func at(year int, month time.Month, day, hour int) time.Time {
	return time.Date(year, month, day, hour, 0, 0, 0, time.UTC)
}

// openGuard puts the state file inside the test's own temp dir: no test writes
// the operator's real budget, and nothing outlives the test.
func openGuard(t *testing.T, limits Limits, now time.Time) (*Guard, string) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "budget.json")
	guard, err := OpenWithClock(path, limits, (&clock{now: now}).Now)
	if err != nil {
		t.Fatalf("open the guard: %v", err)
	}
	return guard, path
}

// readState reads the persisted counters, which is the guard's public state.
func readState(t *testing.T, path string) State {
	t.Helper()
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("state file is unreadable: %v", err)
	}
	var state State
	if err := json.Unmarshal(raw, &state); err != nil {
		t.Fatalf("state file is not JSON: %v", err)
	}
	return state
}

// TestAdmitsExactlyUpToTheMonthlyImageLimitAndRefusesTheNext pins the boundary:
// the limit itself is spent, one more is not.
func TestAdmitsExactlyUpToTheMonthlyImageLimitAndRefusesTheNext(t *testing.T) {
	guard, path := openGuard(t, Limits{ImagesPerMonth: 2, CreditsPerDay: 100}, at(2026, time.December, 7, 10))

	for i := 0; i < 2; i++ {
		decision, err := guard.Admit(1)
		if err != nil {
			t.Fatalf("admission %d failed: %v", i+1, err)
		}
		if !decision.Allowed {
			t.Fatalf("admission %d is inside a two-image month, refused with %+v", i+1, decision)
		}
	}

	decision, err := guard.Admit(1)
	if err != nil {
		t.Fatalf("a refusal is a decision, not an error: %v", err)
	}
	if decision.Allowed {
		t.Fatal("the third image exceeds a two-image month and must be refused")
	}
	if decision.Kind != KindImageBudget {
		t.Fatalf("the refusal must name the image limit, got %q", decision.Kind)
	}
	for _, want := range []string{"images per calendar month", "2"} {
		if !strings.Contains(decision.Message, want) {
			t.Fatalf("the refusal must name the limit reached (%q), got %q", want, decision.Message)
		}
	}

	state := readState(t, path)
	if state.Images != 2 {
		t.Fatalf("spent images = %d, want the limit 2", state.Images)
	}
	if state.Month != "2026-12" {
		t.Fatalf("month = %q, want 2026-12", state.Month)
	}
}

// TestRefusalConsumesNothing is the honesty of the counter: a refused request
// leaves the budget exactly where it was.
func TestRefusalConsumesNothing(t *testing.T) {
	guard, path := openGuard(t, Limits{ImagesPerMonth: 1, CreditsPerDay: 1}, at(2026, time.December, 7, 10))

	first, err := guard.Admit(1)
	if err != nil || !first.Allowed {
		t.Fatalf("the first image is inside the budget: %+v %v", first, err)
	}
	before := guard.Snapshot()

	for i := 0; i < 3; i++ {
		decision, err := guard.Admit(5)
		if err != nil {
			t.Fatalf("refusal %d failed: %v", i+1, err)
		}
		if decision.Allowed {
			t.Fatalf("refusal %d was admitted", i+1)
		}
		if after := guard.Snapshot(); after != before {
			t.Fatalf("a refusal consumed budget: before %+v, after %+v", before, after)
		}
	}
	if persisted := readState(t, path); persisted != before {
		t.Fatalf("a refusal rewrote the counters: file %+v, memory %+v", persisted, before)
	}
}

// TestDailyCreditsRefuseTheDay pins the second limit: credits are a day, not a
// month, so they are the first wall a busy day hits.
func TestDailyCreditsRefuseTheDay(t *testing.T) {
	guard, path := openGuard(t, Limits{ImagesPerMonth: 100, CreditsPerDay: 3}, at(2026, time.December, 7, 10))

	if decision, err := guard.Admit(2); err != nil || !decision.Allowed {
		t.Fatalf("two credits fit a three-credit day: %+v %v", decision, err)
	}
	decision, err := guard.Admit(2)
	if err != nil {
		t.Fatalf("a refusal is a decision, not an error: %v", err)
	}
	if decision.Allowed {
		t.Fatal("four credits exceed a three-credit day and must be refused")
	}
	if decision.Kind != KindCreditBudget {
		t.Fatalf("the refusal must name the credit limit, got %q (message %q)", decision.Kind, decision.Message)
	}
	for _, want := range []string{"credits per day", "3"} {
		if !strings.Contains(decision.Message, want) {
			t.Fatalf("the refusal must name the limit reached (%q), got %q", want, decision.Message)
		}
	}

	state := readState(t, path)
	if state.Credits != 2 {
		t.Fatalf("spent credits = %d, want 2: the refusal consumed budget", state.Credits)
	}
	if state.Images != 2 {
		t.Fatalf("spent images = %d, want 2", state.Images)
	}
}

// TestMonthRolloverResetsImagesWithNoIntervention is S4's calendar clause: the
// new month starts empty without an operator touching the file.
func TestMonthRolloverResetsImagesWithNoIntervention(t *testing.T) {
	now := &clock{now: at(2026, time.December, 31, 23)}
	path := filepath.Join(t.TempDir(), "budget.json")
	guard, err := OpenWithClock(path, Limits{ImagesPerMonth: 1, CreditsPerDay: 1}, now.Now)
	if err != nil {
		t.Fatalf("open the guard: %v", err)
	}

	if decision, err := guard.Admit(1); err != nil || !decision.Allowed {
		t.Fatalf("the first image fits: %+v %v", decision, err)
	}
	if decision, err := guard.Admit(1); err != nil || decision.Allowed {
		t.Fatalf("the second image exhausts a one-image month: %+v %v", decision, err)
	}

	now.Set(at(2027, time.January, 1, 0))
	decision, err := guard.Admit(1)
	if err != nil {
		t.Fatalf("admission in the new month failed: %v", err)
	}
	if !decision.Allowed {
		t.Fatalf("a new calendar month starts with a full budget, got %+v", decision)
	}

	state := readState(t, path)
	if state.Month != "2027-01" || state.Day != "2027-01-01" {
		t.Fatalf("the rollover was not persisted: %+v", state)
	}
	if state.Images != 1 || state.Credits != 1 {
		t.Fatalf("the new month must start counting from zero, got %+v", state)
	}
}

// TestDayRolloverResetsCredits keeps the two windows independent: a new day
// clears the credits and leaves the month's image count alone.
func TestDayRolloverResetsCredits(t *testing.T) {
	now := &clock{now: at(2026, time.December, 7, 22)}
	path := filepath.Join(t.TempDir(), "budget.json")
	guard, err := OpenWithClock(path, Limits{ImagesPerMonth: 100, CreditsPerDay: 1}, now.Now)
	if err != nil {
		t.Fatalf("open the guard: %v", err)
	}

	if decision, err := guard.Admit(1); err != nil || !decision.Allowed {
		t.Fatalf("one credit fits a one-credit day: %+v %v", decision, err)
	}
	if decision, err := guard.Admit(1); err != nil || decision.Allowed {
		t.Fatalf("a second credit exceeds a one-credit day: %+v %v", decision, err)
	}

	now.Set(at(2026, time.December, 8, 7))
	if decision, err := guard.Admit(1); err != nil || !decision.Allowed {
		t.Fatalf("a new day starts with a full daily budget: %+v %v", decision, err)
	}

	state := readState(t, path)
	if state.Day != "2026-12-08" {
		t.Fatalf("day = %q, want 2026-12-08", state.Day)
	}
	if state.Credits != 1 {
		t.Fatalf("credits today = %d, want 1", state.Credits)
	}
	if state.Images != 2 || state.Month != "2026-12" {
		t.Fatalf("the month's images must not be reset by a new day: %+v", state)
	}
}

// TestStateSurvivesARestart is the persistence clause: a restart must not hand
// the month back.
func TestStateSurvivesARestart(t *testing.T) {
	now := at(2026, time.December, 7, 10)
	path := filepath.Join(t.TempDir(), "budget.json")
	limits := Limits{ImagesPerMonth: 1, CreditsPerDay: 10}

	first, err := OpenWithClock(path, limits, (&clock{now: now}).Now)
	if err != nil {
		t.Fatalf("open the guard: %v", err)
	}
	if decision, err := first.Admit(1); err != nil || !decision.Allowed {
		t.Fatalf("the first image fits: %+v %v", decision, err)
	}

	restarted, err := OpenWithClock(path, limits, (&clock{now: now}).Now)
	if err != nil {
		t.Fatalf("reopen the guard: %v", err)
	}
	decision, err := restarted.Admit(1)
	if err != nil {
		t.Fatalf("admission after a restart failed: %v", err)
	}
	if decision.Allowed {
		t.Fatal("the spent month was forgotten on restart, so a restart refunds the budget")
	}
	if got := readState(t, path).Images; got != 1 {
		t.Fatalf("persisted images = %d, want 1", got)
	}
}

// TestConcurrentAdmissionsNeverExceedTheLimit is S4's concurrency clause, and it
// is checked through the persisted file: memory agreeing with itself would not
// survive the next restart.
func TestConcurrentAdmissionsNeverExceedTheLimit(t *testing.T) {
	guard, path := openGuard(t, Limits{ImagesPerMonth: 5, CreditsPerDay: 100}, at(2026, time.December, 7, 10))

	const callers = 20
	var allowed sync.Map
	var wg sync.WaitGroup
	wg.Add(callers)
	for i := 0; i < callers; i++ {
		go func(id int) {
			defer wg.Done()
			decision, err := guard.Admit(1)
			if err != nil {
				t.Errorf("concurrent admission failed: %v", err)
				return
			}
			if decision.Allowed {
				allowed.Store(id, true)
			}
		}(i)
	}
	wg.Wait()

	var admitted int
	allowed.Range(func(any, any) bool { admitted++; return true })
	if admitted != 5 {
		t.Fatalf("%d of %d concurrent requests were admitted, want exactly the limit 5", admitted, callers)
	}
	if got := readState(t, path).Images; got != 5 {
		t.Fatalf("persisted images = %d after concurrent admissions, want 5", got)
	}
}

// TestStateFileIsReplacedNeverTruncated is the atomic-write clause: a reader can
// open the file at any moment and find whole JSON, never a half record. A writer
// that truncated in place would leave the month unreadable and the budget
// unknown.
func TestStateFileIsReplacedNeverTruncated(t *testing.T) {
	guard, path := openGuard(t, Limits{ImagesPerMonth: 5000, CreditsPerDay: 5000}, at(2026, time.December, 7, 10))
	if decision, err := guard.Admit(1); err != nil || !decision.Allowed {
		t.Fatalf("prime the state file: %+v %v", decision, err)
	}

	done := make(chan struct{})
	go func() {
		defer close(done)
		for i := 0; i < 40; i++ {
			if _, err := guard.Admit(1); err != nil {
				t.Errorf("admission failed: %v", err)
				return
			}
		}
	}()

	for {
		select {
		case <-done:
			dir := filepath.Dir(path)
			entries, err := os.ReadDir(dir)
			if err != nil {
				t.Fatalf("read the state directory: %v", err)
			}
			if len(entries) != 1 || entries[0].Name() != filepath.Base(path) {
				t.Fatalf("the state directory must hold only %q, found %v", filepath.Base(path), entries)
			}
			return
		default:
			raw, err := os.ReadFile(path)
			if err != nil {
				t.Fatalf("read the state file: %v", err)
			}
			var state State
			if err := json.Unmarshal(raw, &state); err != nil {
				t.Fatalf("a reader saw a half-written state file (%q): %v", raw, err)
			}
		}
	}
}

// TestCorruptStateIsRefusedAtStartup: an unreadable counter must stop the
// process, because silently starting from zero would hand back a spent month.
func TestCorruptStateIsRefusedAtStartup(t *testing.T) {
	path := filepath.Join(t.TempDir(), "budget.json")
	if err := os.WriteFile(path, []byte(`{"month":`), 0o600); err != nil {
		t.Fatalf("write a corrupt state file: %v", err)
	}
	if _, err := Open(path, Limits{ImagesPerMonth: 1, CreditsPerDay: 1}); err == nil {
		t.Fatal("a corrupt budget state must be refused, never reset to zero")
	} else if !strings.Contains(err.Error(), path) {
		t.Fatalf("the refusal must name the file, got %q", err)
	}
}

// TestLimitsMustBePositive: a limit is a stated number, never an accidental
// "unlimited" from an unset or zero value.
func TestLimitsMustBePositive(t *testing.T) {
	for _, limits := range []Limits{{ImagesPerMonth: 0, CreditsPerDay: 1}, {ImagesPerMonth: 1, CreditsPerDay: 0}} {
		path := filepath.Join(t.TempDir(), "budget.json")
		if _, err := Open(path, limits); err == nil {
			t.Fatalf("limits %+v must be refused", limits)
		}
	}
}

// TestDefaultStatePathHonoursTheStateDirectory documents the default location:
// runtime state belongs in the state directory, never in the repository.
func TestDefaultStatePathHonoursTheStateDirectory(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("XDG_STATE_HOME", dir)
	want := filepath.Join(dir, "nan-proxy", "budget.json")
	if got := DefaultStatePath(); got != want {
		t.Fatalf("DefaultStatePath() = %q, want %q", got, want)
	}
}

// TestTheWindowBoundaryIsUTCNotTheLocalZone pins the promise the README makes. A
// clock five hours behind UTC crosses into January at 19:00 local on 31
// December, and the guard must cross with it: formatting the local time instead
// would hold the old month for another five hours and refuse a full budget.
func TestTheWindowBoundaryIsUTCNotTheLocalZone(t *testing.T) {
	behindUTC := time.FixedZone("UTC-5", -5*60*60)
	now := &clock{now: time.Date(2026, time.December, 31, 18, 0, 0, 0, behindUTC)} // 23:00 UTC
	path := filepath.Join(t.TempDir(), "budget.json")
	guard, err := OpenWithClock(path, Limits{ImagesPerMonth: 1, CreditsPerDay: 1}, now.Now)
	if err != nil {
		t.Fatalf("open the guard: %v", err)
	}

	if decision, err := guard.Admit(1); err != nil || !decision.Allowed {
		t.Fatalf("the first image fits the last hour of the month: %+v %v", decision, err)
	}

	// 21:00 local on 31 December is 02:00 UTC on 1 January: the UTC month and day
	// have both turned while the local calendar still says December.
	now.Set(time.Date(2026, time.December, 31, 21, 0, 0, 0, behindUTC))
	decision, err := guard.Admit(1)
	if err != nil {
		t.Fatalf("admission in the new UTC month failed: %v", err)
	}
	if !decision.Allowed {
		t.Fatalf("the UTC month turned at 19:00 local, so the budget must be full, got %+v", decision)
	}
	state := readState(t, path)
	if state.Month != "2027-01" || state.Day != "2027-01-01" {
		t.Fatalf("the window must be the UTC one: month=%q day=%q, want 2027-01 and 2027-01-01", state.Month, state.Day)
	}
}
