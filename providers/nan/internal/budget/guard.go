// Package budget keeps a durable count of the two things the relay spends on
// the provider's behalf: images per calendar month and credits per day.
//
// It exists because the relay cannot measure what an image costs. The provider
// does not state whether images are billed in credits, what the real monthly
// quota is, or how large an image may be, so the relay writes down its own
// conservative ceiling, persists it, and refuses before it reaches the
// provider. The number is a guess; the ceiling is not.
//
// The counters live in one file that is replaced atomically, so a reader either
// sees the previous month or the current one, never a half-written record. A
// file that cannot be read is a startup error rather than a silent zero: losing
// the count would hand a spent budget back.
package budget

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"time"
)

const (
	// DefaultImagesPerMonth is the monthly image ceiling applied when the
	// operator states none. It is deliberately small: the provider's real
	// monthly quota is unknown, so being wrong here costs a refused image,
	// never an unexpected invoice.
	DefaultImagesPerMonth = 25

	// DefaultCreditsPerDay is the daily credit ceiling applied when the operator
	// states none. Also deliberately small, and for the same reason: whether an
	// image consumes credits at all is unknown, so one day is where a runaway
	// loop is caught.
	DefaultCreditsPerDay = 10
)

const (
	// KindImageBudget is the refusal reason for the monthly image ceiling.
	KindImageBudget = "image_budget"
	// KindCreditBudget is the refusal reason for the daily credit ceiling.
	KindCreditBudget = "credit_budget"
)

// creditsPerImage is the assumption the daily credit ceiling rests on. What the
// provider charges for an image cannot be observed here, so each image is
// debited as one credit. A provider that charges more per image is still
// metered, only at the cheaper rate — which is exactly why both ceilings
// default low.
const creditsPerImage = 1

// Limits are the two ceilings. Both are required: an absent number is a
// configuration defect, never "unlimited".
type Limits struct {
	// ImagesPerMonth caps accepted image requests per calendar month, counting
	// the images each request declares.
	ImagesPerMonth int
	// CreditsPerDay caps the credits spent per calendar day, where each image is
	// debited as one credit.
	CreditsPerDay int
}

// State is what the guard persists: the two windows and what was spent in them.
// It is also the state file's shape, so anyone can read the counters.
type State struct {
	Month   string `json:"month"`
	Images  int    `json:"images"`
	Day     string `json:"day"`
	Credits int    `json:"credits"`
}

// Decision is the guard's answer. A refusal is a decision, not an error: the
// caller is expected to answer it, and Kind names the limit that refused.
type Decision struct {
	Allowed bool
	Kind    string
	Message string
}

// Guard meters one class of spending. It is safe for concurrent use: every
// decision is taken under one lock, so two requests cannot both see the last
// free image.
type Guard struct {
	mu     sync.Mutex
	path   string
	limits Limits
	clock  func() time.Time
	state  State
}

// Open reads the guard's state from path, or starts empty when no file exists
// yet. A file that exists but cannot be read is an error: an unknown count must
// stop the process instead of restarting the month.
func Open(path string, limits Limits) (*Guard, error) {
	return OpenWithClock(path, limits, time.Now)
}

// OpenWithClock is Open with an injectable clock, so a calendar rollover is a
// decision in a test instead of a wait.
func OpenWithClock(path string, limits Limits, clock func() time.Time) (*Guard, error) {
	if err := limits.validate(); err != nil {
		return nil, err
	}
	if path == "" {
		return nil, errors.New("budget state needs a file path")
	}
	if clock == nil {
		clock = time.Now
	}
	guard := &Guard{path: path, limits: limits, clock: clock}

	raw, err := os.ReadFile(path)
	switch {
	case err == nil:
		if err := json.Unmarshal(raw, &guard.state); err != nil {
			return nil, fmt.Errorf("budget state %q is not readable: %w", path, err)
		}
		if err := guard.state.validate(); err != nil {
			return nil, fmt.Errorf("budget state %q: %w", path, err)
		}
	case !os.IsNotExist(err):
		return nil, fmt.Errorf("budget state %q is not readable: %w", path, err)
	}
	return guard, nil
}

// Admit asks to spend images and answers whether it may. An admission consumes
// the budget and persists it before returning; a refusal consumes nothing.
//
// The debit happens here, before the provider is contacted, because the provider
// may bill a request it never finishes. Over-counting an unusual failure is the
// cheap direction to be wrong in.
func (g *Guard) Admit(images int) (Decision, error) {
	if images < 1 {
		images = 1
	}
	credits := images * creditsPerImage

	g.mu.Lock()
	defer g.mu.Unlock()

	// A calendar window that moved is a fresh budget, and it is applied before
	// anything is checked: the month rolls over with no operator involved.
	moved := g.roll(g.clock())

	if g.state.Images+images > g.limits.ImagesPerMonth {
		return g.refuse(moved, KindImageBudget, fmt.Sprintf(
			"image budget exhausted: %d of %d images per calendar month already spent",
			g.state.Images, g.limits.ImagesPerMonth))
	}
	if g.state.Credits+credits > g.limits.CreditsPerDay {
		return g.refuse(moved, KindCreditBudget, fmt.Sprintf(
			"credit budget exhausted: %d of %d credits per day already spent",
			g.state.Credits, g.limits.CreditsPerDay))
	}

	g.state.Images += images
	g.state.Credits += credits
	if err := g.persist(); err != nil {
		return Decision{}, err
	}
	return Decision{Allowed: true}, nil
}

// Snapshot reports the counters as they stand, for metrics and for the caller
// that wants to say what is left.
func (g *Guard) Snapshot() State {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.state
}

// refuse answers a request without spending. The counters are rewritten only
// when the calendar moved under the refusal, because the new window is a fact
// worth persisting and the refusal is not.
func (g *Guard) refuse(moved bool, kind, message string) (Decision, error) {
	if moved {
		if err := g.persist(); err != nil {
			return Decision{}, err
		}
	}
	return Decision{Kind: kind, Message: message}, nil
}

// roll opens the windows the clock has moved into. Both windows are UTC, which
// is what the README promises: a local timezone would move the boundary with the
// machine. It reports whether the stored state changed, so a refusal does not
// rewrite an unchanged file.
func (g *Guard) roll(now time.Time) bool {
	now = now.UTC()
	moved := false
	if month := now.Format("2006-01"); g.state.Month != month {
		g.state.Month = month
		g.state.Images = 0
		moved = true
	}
	if day := now.Format("2006-01-02"); g.state.Day != day {
		g.state.Day = day
		g.state.Credits = 0
		moved = true
	}
	return moved
}

// persist writes the counters to a temporary file beside the state file and
// renames it into place. The rename is the atomic step: a concurrent reader
// opens either the previous file or the new one, and a crash leaves the previous
// count rather than a truncated record.
func (g *Guard) persist() error {
	dir := filepath.Dir(g.path)
	if dir != "." && dir != "" {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return fmt.Errorf("budget state directory %q: %w", dir, err)
		}
	}
	payload, err := json.Marshal(g.state)
	if err != nil {
		return err
	}
	payload = append(payload, '\n')

	temp, err := os.CreateTemp(dir, ".budget-*.json")
	if err != nil {
		return fmt.Errorf("budget state %q: %w", g.path, err)
	}
	name := temp.Name()
	if _, err := temp.Write(payload); err != nil {
		temp.Close()
		os.Remove(name)
		return fmt.Errorf("budget state %q: %w", g.path, err)
	}
	if err := temp.Sync(); err != nil {
		temp.Close()
		os.Remove(name)
		return fmt.Errorf("budget state %q: %w", g.path, err)
	}
	if err := temp.Close(); err != nil {
		os.Remove(name)
		return fmt.Errorf("budget state %q: %w", g.path, err)
	}
	if err := os.Rename(name, g.path); err != nil {
		os.Remove(name)
		return fmt.Errorf("budget state %q: %w", g.path, err)
	}
	return nil
}

// DefaultStatePath is where the counters live when the operator names no file:
// the XDG state directory, never the repository, because runtime state does not
// belong in a checkout. An empty result means no state directory could be
// resolved, and the caller must ask for one instead of guessing.
func DefaultStatePath() string {
	if dir := os.Getenv("XDG_STATE_HOME"); dir != "" {
		return filepath.Join(dir, "nan-proxy", "budget.json")
	}
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return ""
	}
	return filepath.Join(home, ".local", "state", "nan-proxy", "budget.json")
}

func (l Limits) validate() error {
	if l.ImagesPerMonth < 1 {
		return fmt.Errorf("budget limit imagesPerMonth must be >= 1, got %d", l.ImagesPerMonth)
	}
	if l.CreditsPerDay < 1 {
		return fmt.Errorf("budget limit creditsPerDay must be >= 1, got %d", l.CreditsPerDay)
	}
	return nil
}

func (s State) validate() error {
	if s.Images < 0 || s.Credits < 0 {
		return fmt.Errorf("counters cannot be negative: %+v", s)
	}
	return nil
}
