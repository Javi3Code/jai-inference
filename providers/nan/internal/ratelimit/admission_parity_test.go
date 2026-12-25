package ratelimit

// Cross-language admission parity conformance (S2, ODD audit-hardening-wave
// T3): the Rust core (rate-limiter-adapter) and this Go bucket implement
// admission independently. The shared fixture contracts/admission-parity-v1.json
// is the single source of truth — this file and the Rust conformance test
// (rate-limiter-adapter/tests/admission_parity_tests.rs) both read it and
// neither hardcodes the vectors, following the established loop-guard /
// usage-v1 tripwire pattern.
//
// Only scenarios marked for "go" run here: the bucket expresses the
// sliding-window RPM accounting (window slide, exact edge, weight sum vs
// limit at weight 1) and the FIFO expiry order observable through RetryAfter.
// The Rust-only scenarios (weighted costs above 1, concurrency slots, TTL
// reclaim) are pinned by the Rust test alone — the bucket has no surface for
// them, so they are not cross-stack parity claims.
//
// Timing is deterministic: every scenario runs on a manually advanced clock
// wired through NewWithClock, never on real-clock sleeps.

import (
	"encoding/json"
	"os"
	"path/filepath"
	"sync"
	"testing"
	"time"
)

// parityClock is the manually advanced clock the scenarios run on: Now is
// always base + advanced, and Advance moves it forward (never backwards).
type parityClock struct {
	mu sync.Mutex
	at time.Time
}

func newParityClock() *parityClock {
	return &parityClock{at: time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)}
}

func (c *parityClock) Now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.at
}

func (c *parityClock) Advance(d time.Duration) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.at = c.at.Add(d)
}

// ── Fixture model ──

type parityFixture struct {
	Contract      string           `json:"contract"`
	Version       string           `json:"version"`
	WindowSeconds int              `json:"window_seconds"`
	Scenarios     []parityScenario `json:"scenarios"`
}

type parityScenario struct {
	ID      string       `json:"id"`
	Summary string       `json:"summary"`
	Stacks  []string     `json:"stacks"`
	Config  parityConfig `json:"config"`
	Steps   []parityStep `json:"steps"`
}

type parityConfig struct {
	RPMLimit      *int `json:"rpm_limit"`
	WindowSeconds int  `json:"window_seconds"`
}

// parityStep carries the fields the Go-expressible ops use. Fields of ops
// the bucket cannot express (hold, expect_state, reclaim) are never present
// in a shared scenario — the shape test below enforces that — and unknown
// JSON fields are ignored by encoding/json.
type parityStep struct {
	Op     string `json:"op"`
	MS     *int64 `json:"ms"`
	Expect string `json:"expect"`
	Weight *int   `json:"weight"`
	Hold   *bool  `json:"hold"`
}

// loadAdmissionParityFixture reads the shared fixture. The test's cwd is the
// package directory providers/nan/internal/ratelimit, so the fixture is four
// levels up — the same resolution the loop-guard tripwire uses.
func loadAdmissionParityFixture(t *testing.T) parityFixture {
	t.Helper()
	path := filepath.Join("..", "..", "..", "..", "contracts", "admission-parity-v1.json")
	body, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read the shared admission-parity fixture %s: %v", path, err)
	}
	var fixture parityFixture
	if err := json.Unmarshal(body, &fixture); err != nil {
		t.Fatalf("parse the shared admission-parity fixture %s: %v", path, err)
	}
	return fixture
}

func scenarioHasGo(scenario parityScenario) bool {
	for _, stack := range scenario.Stacks {
		if stack == "go" {
			return true
		}
	}
	return false
}

// ── Conformance tests ──

// TestAdmissionParityFixtureShape pins the fixture's version and shape, and
// that every scenario marked for Go uses only ops the bucket can express — a
// vector the bucket cannot run must never sneak into a shared scenario.
func TestAdmissionParityFixtureShape(t *testing.T) {
	fixture := loadAdmissionParityFixture(t)
	if fixture.Contract != "admission-parity" {
		t.Fatalf("contract = %q, want %q", fixture.Contract, "admission-parity")
	}
	if fixture.Version != "v1" {
		t.Fatalf("version = %q, want %q", fixture.Version, "v1")
	}
	if fixture.WindowSeconds != 60 {
		t.Fatalf("window_seconds = %d, want 60 (the bucket window is fixed)", fixture.WindowSeconds)
	}
	if len(fixture.Scenarios) == 0 {
		t.Fatal("the fixture carries no scenarios")
	}

	seen := map[string]bool{}
	shared, rustOnly := 0, 0
	for _, scenario := range fixture.Scenarios {
		if scenario.ID == "" {
			t.Fatal("a scenario carries no id")
		}
		if seen[scenario.ID] {
			t.Fatalf("duplicate scenario id %s", scenario.ID)
		}
		seen[scenario.ID] = true
		if len(scenario.Stacks) == 0 {
			t.Fatalf("%s: no stacks", scenario.ID)
		}
		for _, stack := range scenario.Stacks {
			if stack != "rust" && stack != "go" {
				t.Fatalf("%s: unknown stack %q", scenario.ID, stack)
			}
		}
		if scenario.Config.WindowSeconds != fixture.WindowSeconds {
			t.Fatalf("%s: window_seconds = %d, want the fixture window %d",
				scenario.ID, scenario.Config.WindowSeconds, fixture.WindowSeconds)
		}
		if len(scenario.Steps) == 0 {
			t.Fatalf("%s: no steps", scenario.ID)
		}

		if scenarioHasGo(scenario) {
			shared++
			if scenario.Config.RPMLimit == nil || *scenario.Config.RPMLimit < 1 {
				t.Fatalf("%s: a shared scenario needs an RPM limit", scenario.ID)
			}
			for i, step := range scenario.Steps {
				switch step.Op {
				case "advance":
					if step.MS == nil {
						t.Fatalf("%s step %d: advance needs ms", scenario.ID, i)
					}
				case "attempt":
					if step.Weight != nil && *step.Weight != 1 {
						t.Fatalf("%s step %d: the bucket cannot express weight > 1", scenario.ID, i)
					}
					if step.Hold != nil {
						t.Fatalf("%s step %d: the bucket cannot hold slots", scenario.ID, i)
					}
					if step.Expect != "admit" && step.Expect != "reject" {
						t.Fatalf("%s step %d: unknown expect %q", scenario.ID, i, step.Expect)
					}
				case "expect_retry_after_ms":
					if step.MS == nil {
						t.Fatalf("%s step %d: expect_retry_after_ms needs ms", scenario.ID, i)
					}
				default:
					t.Fatalf("%s step %d: op %q is not Go-expressible and must not be in a shared scenario",
						scenario.ID, i, step.Op)
				}
			}
		} else {
			rustOnly++
			if len(scenario.Stacks) != 1 || scenario.Stacks[0] != "rust" {
				t.Fatalf("%s: a non-shared scenario must be marked rust-only", scenario.ID)
			}
		}
	}
	if shared == 0 {
		t.Fatal("no shared (rust+go) scenarios")
	}
	if rustOnly == 0 {
		t.Fatal("no rust-only scenarios")
	}
}

// TestAdmissionParitySharedScenarios runs every scenario marked for Go
// against the bucket on the fake clock and asserts the fixture's observable
// outcomes: the admit/refuse decision of every attempt and the reported
// wait (RetryAfter) wherever the scenario pins it. The Rust conformance test
// asserts the same outcomes for the same scenarios.
func TestAdmissionParitySharedScenarios(t *testing.T) {
	fixture := loadAdmissionParityFixture(t)
	for _, scenario := range fixture.Scenarios {
		if !scenarioHasGo(scenario) {
			continue
		}
		t.Run(scenario.ID, func(t *testing.T) {
			if scenario.Config.RPMLimit == nil {
				t.Fatal("a shared scenario needs an RPM limit")
			}
			clock := newParityClock()
			limiter := NewWithClock(*scenario.Config.RPMLimit, clock.Now)
			const key = "parity"

			for i, step := range scenario.Steps {
				switch step.Op {
				case "advance":
					clock.Advance(time.Duration(*step.MS) * time.Millisecond)
				case "attempt":
					ok := limiter.Allow(key)
					if step.Expect == "admit" && !ok {
						t.Fatalf("step %d: expected admission, got refusal", i)
					}
					if step.Expect == "reject" && ok {
						t.Fatalf("step %d: expected refusal, got admission", i)
					}
				case "expect_retry_after_ms":
					want := time.Duration(*step.MS) * time.Millisecond
					if got := limiter.RetryAfter(key); got != want {
						t.Fatalf("step %d: retry-after = %v, want %v", i, got, want)
					}
				default:
					t.Fatalf("step %d: op %q must not reach the runner", i, step.Op)
				}
			}
		})
	}
}
