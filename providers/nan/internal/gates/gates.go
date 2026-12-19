// Package gates reads the artifact the platform renders from its manifest
// (`jai-full-agent.gates/v1`) and answers the only question the relay asks:
// which limits apply to the upstream I am about to serve, and are they in
// force at all?
//
// The distinction between "declared" and "enforcing" is the point of the type.
// A gate with enforced:false records intent for a proxy that does not exist
// yet; treating it as enforcing would apply numbers nobody is honouring, and
// ignoring it silently would hide the gap. Callers must ask for an enforcing
// gate explicitly, and the service refuses to start otherwise.
//
// The artifact is the only source of numbers a gate states. A relay that needs
// different numbers than the platform currently renders may additionally load
// one local limits file (LoadLimits) in the same shape as a gate's "limits"
// object and merge it in (Limits.Override). That is an explicit, validated,
// operator-stated override of what the gate declared, never a default
// substituted for a limit the artifact left empty.
package gates

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"regexp"
	"sort"
	"strings"
	"sync"
)

// Schema is the only artifact version this relay understands.
const Schema = "jai-full-agent.gates/v1"

// Limits are the measured numbers. A nil field is a limit the manifest did not
// state, and it is never replaced by a default here.
type Limits struct {
	MaxConcurrent     *int `json:"maxConcurrent,omitempty"`
	RequestsPerMinute *int `json:"requestsPerMinute,omitempty"`
	SlotTTLSecs       *int `json:"slotTtlSecs,omitempty"`
	// QueueWaitMs bounds how long a request may wait for a concurrency slot
	// before the relay answers 429 concurrency_limit: a request that finds its
	// bound full waits up to this many milliseconds instead of being refused at
	// once. 0 keeps instant refusal; a negative value is an invalid config.
	// The manifest may leave it unstated, and an unstated field is still "not
	// stated" here — the relay applies its own stated default
	// (relay.DefaultQueueWaitMs) as a behaviour choice, never as a measured
	// number this package would invent.
	QueueWaitMs *int `json:"queueWaitMs,omitempty"`
	// MaxQueued bounds how many requests may wait for a slot at once. 0 means
	// no queueing (refuse at once); a negative value is an invalid config. A
	// request arriving when maxQueued requests are already waiting is refused at
	// once with 429 concurrency_limit. Unstated takes the relay's own stated
	// default (relay.DefaultMaxQueued), for the same reason QueueWaitMs does.
	MaxQueued *int `json:"maxQueued,omitempty"`
	// MaxConcurrentPerModel optionally subdivides MaxConcurrent per model: a
	// request naming a model in the map takes a slot from that model's own
	// pool instead of the global one, because upstream meters concurrency per
	// model. The map may only subdivide what the gate declares: every value
	// must be >= 1, MaxConcurrent must be stated, and the values must not sum
	// above it. An absent map means today's single global pool.
	MaxConcurrentPerModel map[string]int `json:"maxConcurrentPerModel,omitempty"`
	// MaxConcurrentUnlisted caps the in-flight count of every model the
	// per-model map does not name — the strict policy for unlisted traffic:
	// an unlisted model never falls into an unlimited shared pool. The bound
	// is per unlisted model name. When the limits state no value, the relay
	// applies its own stated default (relay.DefaultMaxConcurrentUnlisted,
	// clamped to MaxConcurrent) — a behaviour choice, never a measured number
	// this package would invent. A stated value must be >= 1: an explicit 0 is
	// refused by name, because a zero cap would stall every unlisted model.
	MaxConcurrentUnlisted *int `json:"maxConcurrentUnlisted,omitempty"`
}

// Gate meters one upstream through one local proxy.
type Gate struct {
	ID       string `json:"id"`
	Kind     string `json:"kind"`
	Upstream string `json:"upstream"`
	// UpstreamBaseURL is where the proxy forwards once the caller is admitted.
	// It cannot come from the provider's own baseUrl: the platform rewrites that
	// one to this proxy, so the real address travels with the gate.
	UpstreamBaseURL string `json:"upstreamBaseUrl,omitempty"`
	// Enforced is a pointer so an absent field can mean "true" without losing
	// the ability to say "false".
	Enforced *bool `json:"enforced,omitempty"`
	Proxy    struct {
		ID      string `json:"id"`
		BaseURL string `json:"baseUrl"`
	} `json:"proxy"`
	Limits   Limits `json:"limits"`
	Provider struct {
		ID      string   `json:"id"`
		BaseURL string   `json:"baseUrl"`
		Models  []string `json:"models"`
	} `json:"provider"`
}

// Enforcing reports whether this gate's limits are in force. Absent means
// enforcing: a gate exists to meter, and opting out is explicit.
func (g Gate) Enforcing() bool { return g.Enforced == nil || *g.Enforced }

// IsRateLimitKind reports whether a gate kind meters traffic: "rate-limit" is
// the kind the platform renders, "concurrency" is the same contract under the
// other name. Anything else — including an empty kind — is not a rate-limit
// kind. The startup guard (T2) fires on these kinds when the gate states no
// limits and no local override supplies them.
func IsRateLimitKind(kind string) bool {
	return kind == "rate-limit" || kind == "concurrency"
}

// Empty reports whether the limits object states nothing at all: every field
// unstated and no per-model map. An explicitly empty per-model map states
// nothing and stays empty. This is the shape the startup guard refuses on a
// rate-limit gate: with no numbers the relay would serve unlimited
// concurrency, which is the unmetered traffic this package exists to prevent.
func (l Limits) Empty() bool {
	return l.MaxConcurrent == nil &&
		l.RequestsPerMinute == nil &&
		l.SlotTTLSecs == nil &&
		l.QueueWaitMs == nil &&
		l.MaxQueued == nil &&
		l.MaxConcurrentUnlisted == nil &&
		len(l.MaxConcurrentPerModel) == 0
}

// UnmeteredRefusal is the startup guard (T2) as one named rule: it reports the
// refusal a gate must meet when running it would serve unmetered traffic —
// unlimited concurrency, slotsMax 0 admitting every request — or nil when the
// gate starts as before. The guard is additive: it fires only on an enforcing
// rate-limit/concurrency gate with no usable numbers in force and no --limits
// override, and it answers with exactly one refusal per defect shape:
//
//   - empty limits: every field unstated — the relay would serve unlimited
//     concurrency, and the only fix is stating numbers (an override or a
//     render into the manifest).
//   - a stated maxConcurrent below 1: set but invalid, refused by its own
//     name — never as empty limits. An explicit 0 is a statement, not an
//     absence, so Empty() cannot see it; validation refuses the number on
//     every path that loads it, and this is the guard's own named answer for
//     the shape, so the two defects are never conflated.
//
// A gate explicitly disabled (enforced: false) is never refused by this guard,
// whatever its limits say: the operator stated "do not meter this upstream",
// and the relay answers that with its own named refusal ("declared but not
// enforcing") — the empty-limits guard naming "empty limits" there would name
// the wrong defect. An explicit valid override states the numbers and wins, and
// a gate that is not a rate-limit kind stays out of the guard's way.
func UnmeteredRefusal(gate Gate, overrideSupplied bool) error {
	if overrideSupplied || !gate.Enforcing() || !IsRateLimitKind(gate.Kind) {
		return nil
	}
	if gate.Limits.MaxConcurrent != nil && *gate.Limits.MaxConcurrent < 1 {
		return fmt.Errorf("gate %s states maxConcurrent %d: a stated concurrency limit must be >= 1 — set but invalid, refused by name; fix the number in the manifest artifact or pass --limits <file> with a valid maxConcurrent", gate.ID, *gate.Limits.MaxConcurrent)
	}
	if gate.Limits.Empty() {
		return fmt.Errorf("gate %s is a %s gate with empty limits: the relay would serve unlimited concurrency; pass --limits <file> with the numbers, or render limits into the manifest artifact", gate.ID, gate.Kind)
	}
	return nil
}

// Capabilities reports the capability flags these limits state: one flag per
// metering dimension, true when the artifact states a number for it and false
// when it left the dimension unstated — an unstated dimension is unmetered,
// and this package never substitutes a default for a measured number. The two
// queue dimensions are always true: the relay states a default for them
// (DefaultQueueWaitMs, DefaultMaxQueued), so a slot wait is in force even
// when the artifact is silent. The image budget is owned by the relay, not by
// the gate, so it is not a flag here; the caller reports it separately.
func (l Limits) Capabilities() map[string]bool {
	return map[string]bool{
		"maxConcurrent":         l.MaxConcurrent != nil,
		"requestsPerMinute":     l.RequestsPerMinute != nil,
		"slotTtlSecs":           l.SlotTTLSecs != nil,
		"queueWaitMs":           true,
		"maxQueued":             true,
		"maxConcurrentPerModel": len(l.MaxConcurrentPerModel) > 0,
	}
}

// Document is the rendered artifact.
type Document struct {
	Schema        string `json:"schema"`
	GeneratedFrom struct {
		Manifest string `json:"manifest"`
		Preset   string `json:"preset"`
	} `json:"generatedFrom"`
	Gates []Gate `json:"gates"`
}

// Load reads and validates the artifact at path.
func Load(path string) (*Document, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("read gates artifact: %w", err)
	}
	return Parse(raw)
}

// Parse validates an artifact. Every rejection here is a configuration defect
// the relay must not paper over: serving with a document it does not
// understand would mean serving with limits nobody stated.
func Parse(raw []byte) (*Document, error) {
	var doc Document
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil, fmt.Errorf("parse gates artifact: %w", err)
	}
	if doc.Schema != Schema {
		return nil, fmt.Errorf("unsupported gates schema %q, want %q", doc.Schema, Schema)
	}
	seen := make(map[string]string, len(doc.Gates))
	for _, gate := range doc.Gates {
		if gate.ID == "" || gate.Upstream == "" {
			return nil, errors.New("gate without id or upstream")
		}
		if gate.Proxy.BaseURL == "" {
			return nil, fmt.Errorf("gate %s has no proxy baseUrl", gate.ID)
		}
		if gate.Kind == "rate-limit" && gate.UpstreamBaseURL == "" {
			return nil, fmt.Errorf("gate %s is a metering gate without upstreamBaseUrl: it does not say where to forward", gate.ID)
		}
		if gate.UpstreamBaseURL != "" && gate.UpstreamBaseURL == gate.Proxy.BaseURL {
			return nil, fmt.Errorf("gate %s forwards to its own proxy %s: a self-proxy meters nothing", gate.ID, gate.Proxy.BaseURL)
		}
		if other, dup := seen[gate.Upstream]; dup {
			return nil, fmt.Errorf("gates %s and %s both meter upstream %s", other, gate.ID, gate.Upstream)
		}
		seen[gate.Upstream] = gate.ID
		if err := gate.Limits.validate("gate " + gate.ID); err != nil {
			return nil, err
		}
	}
	return &doc, nil
}

// LoadLimits reads and validates a standalone limits object from path. The
// file carries exactly the object a gate's "limits" field carries, so the
// numbers documented for the manifest can be copied into it without
// translation.
func LoadLimits(path string) (Limits, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return Limits{}, fmt.Errorf("read limits override: %w", err)
	}
	return ParseLimits(raw, path)
}

// ParseLimits validates one standalone limits object with the same rules a
// rendered gate's limits must satisfy, and names source in every error.
//
// Unknown fields are rejected here, unlike in the artifact: the artifact is
// generated from a manifest by one renderer, while this object is typed by an
// operator, so a misspelt limit must be refused instead of silently leaving
// the dimension unmetered — the exact failure the override exists to remove.
func ParseLimits(raw []byte, source string) (Limits, error) {
	trimmed := bytes.TrimSpace(raw)
	if len(trimmed) == 0 || trimmed[0] != '{' {
		return Limits{}, fmt.Errorf("limits override %s must be a JSON object, the same shape a gate's limits field carries", source)
	}
	decoder := json.NewDecoder(bytes.NewReader(trimmed))
	decoder.DisallowUnknownFields()
	var limits Limits
	if err := decoder.Decode(&limits); err != nil {
		return Limits{}, fmt.Errorf("parse limits override %s: %w", source, err)
	}
	if _, err := decoder.Token(); !errors.Is(err, io.EOF) {
		return Limits{}, fmt.Errorf("parse limits override %s: trailing data after the limits object", source)
	}
	if err := limits.validateNumbers("limits override " + source); err != nil {
		return Limits{}, err
	}
	return limits, nil
}

// Override merges an operator-supplied override into these limits and returns
// the numbers in force. A field the override states wins; a field it leaves out
// keeps what the gate declared, so a local override never silently drops a
// limit the manifest stated. An explicit empty maxConcurrentPerModel is a
// stated replacement and clears the gate's map: absent and empty are different
// statements.
//
// The merged result is validated with the same rules a rendered gate gets, on
// the merged numbers: an override that shrinks maxConcurrent below the gate's
// per-model sum is refused instead of silently winning. source names the
// override file in every error.
func (l Limits) Override(override Limits, source string) (Limits, error) {
	merged := l
	if override.MaxConcurrent != nil {
		merged.MaxConcurrent = override.MaxConcurrent
	}
	if override.RequestsPerMinute != nil {
		merged.RequestsPerMinute = override.RequestsPerMinute
	}
	if override.SlotTTLSecs != nil {
		merged.SlotTTLSecs = override.SlotTTLSecs
	}
	if override.QueueWaitMs != nil {
		merged.QueueWaitMs = override.QueueWaitMs
	}
	if override.MaxQueued != nil {
		merged.MaxQueued = override.MaxQueued
	}
	if override.MaxConcurrentPerModel != nil {
		merged.MaxConcurrentPerModel = override.MaxConcurrentPerModel
	}
	if override.MaxConcurrentUnlisted != nil {
		merged.MaxConcurrentUnlisted = override.MaxConcurrentUnlisted
	}
	if err := merged.validate("limits override " + source); err != nil {
		return Limits{}, err
	}
	return merged, nil
}

// For returns the gate metering upstream, whether or not it is enforcing.
func (d *Document) For(upstream string) (Gate, bool) {
	for _, gate := range d.Gates {
		if gate.Upstream == upstream {
			return gate, true
		}
	}
	return Gate{}, false
}

// Enforcing returns the gate metering upstream only when its limits are in
// force, which is what a service needs before it serves anything.
func (d *Document) Enforcing(upstream string) (Gate, error) {
	gate, ok := d.For(upstream)
	if !ok {
		return Gate{}, fmt.Errorf("no gate meters upstream %s in %s", upstream, Schema)
	}
	if !gate.Enforcing() {
		return Gate{}, fmt.Errorf("gate %s is declared but not enforcing upstream %s", gate.ID, upstream)
	}
	return gate, nil
}

// validate applies every rule a complete limits object must satisfy: the
// numbers themselves, and the subdivision rule, which needs the whole the
// per-model map subdivides. It is what a rendered gate's limits go through.
func (l Limits) validate(scope string) error {
	if err := l.validateNumbers(scope); err != nil {
		return err
	}
	if len(l.MaxConcurrentPerModel) > 0 {
		if l.MaxConcurrent == nil {
			return fmt.Errorf("%s states maxConcurrentPerModel without maxConcurrent: a subdivision needs the whole it subdivides", scope)
		}
		total := 0
		for _, value := range l.MaxConcurrentPerModel {
			total += value
		}
		if total > *l.MaxConcurrent {
			return fmt.Errorf("%s per-model concurrency sums to %d, above maxConcurrent %d", scope, total, *l.MaxConcurrent)
		}
	}
	return nil
}

// validateNumbers applies the rules a limits object can be judged on alone:
// every stated number is at least 1, including each per-model pool. A partial
// override states only some of the object, so the subdivision rule cannot run
// on it — the whole may come from the gate — and Override applies it to the
// merged numbers instead.
func (l Limits) validateNumbers(scope string) error {
	for name, value := range map[string]*int{
		"maxConcurrent":         l.MaxConcurrent,
		"requestsPerMinute":     l.RequestsPerMinute,
		"slotTtlSecs":           l.SlotTTLSecs,
		"maxConcurrentUnlisted": l.MaxConcurrentUnlisted,
	} {
		if value != nil && *value < 1 {
			return fmt.Errorf("%s limit %s must be >= 1, got %d", scope, name, *value)
		}
	}
	for model, value := range l.MaxConcurrentPerModel {
		if value < 1 {
			return fmt.Errorf("%s per-model concurrency for %s must be >= 1, got %d", scope, model, value)
		}
	}
	// queueWaitMs states a duration and maxQueued a queue size: 0 is a
	// meaningful statement (instant refusal, no queueing), so their rule is
	// >= 0 rather than the >= 1 the concurrency numbers carry.
	for _, field := range []struct {
		name  string
		value *int
	}{
		{"queueWaitMs", l.QueueWaitMs},
		{"maxQueued", l.MaxQueued},
	} {
		if field.value != nil && *field.value < 0 {
			return fmt.Errorf("%s limit %s must be >= 0, got %d", scope, field.name, *field.value)
		}
	}
	// The normalization collision rule is a property of the map alone, so it
	// runs here too: a partial override is judged on the map it states.
	if err := PerModelNameCollisions(l.MaxConcurrentPerModel); err != nil {
		return fmt.Errorf("%s %w", scope, err)
	}
	return nil
}

// modelDateSuffix and modelVersionSuffix are the known trailing version
// markers NormalizeModelName strips: a date-like -YYYYMMDD and a -v<digits>
// version segment. They are a documented, fixed set — the relay never guesses
// model identities or fetches a vendor catalog.
var (
	modelDateSuffix    = regexp.MustCompile(`-\d{8}$`)
	modelVersionSuffix = regexp.MustCompile(`-v\d{1,3}$`)
)

// NormalizeModelName is the documented normalization the per-model lookup falls
// back to after an exact match: lowercase, trim, strip the provider prefix
// ("nan/"), and strip the known draft/version suffixes (-draft, -preview,
// -latest, a date-like -YYYYMMDD, and a -v<digits> version marker), repeatedly
// so "x-draft-20250605" normalizes like "x". It normalizes strings only: it
// never invents or fetches model identities, and a trailing segment that is not
// a known marker stays.
//
// The result is memoized by exact input name (S4): the relay calls this inside
// the global slotsMu on every admission and waiter wake, and the strip loop runs
// two regexes per pass, so repeated names become a lookup. The memo is a plain
// map with a hard cap: at most modelNameCacheLimit entries exist at any moment,
// and overflow resets the map instead of growing it. That is why it stays
// bounded — the cap is a construction property, not an eviction policy that can
// lag — and it is concurrency-safe under a mutex: normalization is a pure
// function of its input, so a hit, a miss, a concurrent compute and a reset all
// return the same output today's code would.
func NormalizeModelName(name string) string {
	modelNameCacheMu.Lock()
	if cached, ok := modelNameCache[name]; ok {
		modelNameCacheMu.Unlock()
		return cached
	}
	modelNameCacheMu.Unlock()

	normalized := normalizeModelNameUncached(name)

	modelNameCacheMu.Lock()
	if len(modelNameCache) >= modelNameCacheLimit {
		modelNameCache = make(map[string]string, modelNameCacheLimit)
	}
	modelNameCache[name] = normalized
	modelNameCacheMu.Unlock()
	return normalized
}

// modelNameCacheLimit bounds the memoization: a fixed-size map, never a growing
// one. Model names arrive from request bodies as well as the gate artifact, so
// a flood of unique names must not turn the memo into unbounded memory; on
// overflow the map resets and recomputation resumes, which is cheap because
// normalization is a pure function.
const modelNameCacheLimit = 1024

var (
	modelNameCacheMu sync.Mutex
	modelNameCache   = make(map[string]string, modelNameCacheLimit)
)

// normalizeModelNameUncached is the normalization itself, without the memo.
func normalizeModelNameUncached(name string) string {
	normalized := strings.ToLower(strings.TrimSpace(name))
	normalized = strings.TrimPrefix(normalized, "nan/")
	for {
		stripped := normalized
		for _, marker := range []string{"-draft", "-preview", "-latest"} {
			stripped = strings.TrimSuffix(stripped, marker)
		}
		stripped = modelDateSuffix.ReplaceAllString(stripped, "")
		stripped = modelVersionSuffix.ReplaceAllString(stripped, "")
		if stripped == normalized {
			return normalized
		}
		normalized = stripped
	}
}

// PerModelNameCollisions reports two distinct per-model keys that normalize to
// the same model name: the relay would have to pick one pool for both, so the
// map is refused with a named error instead of silently merged. Keys are
// visited in sorted order, so the report is deterministic.
func PerModelNameCollisions(perModel map[string]int) error {
	models := make([]string, 0, len(perModel))
	for model := range perModel {
		models = append(models, model)
	}
	sort.Strings(models)
	seen := make(map[string]string, len(perModel))
	for _, model := range models {
		normalized := NormalizeModelName(model)
		if other, dup := seen[normalized]; dup {
			return fmt.Errorf("per-model concurrency keys %q and %q both normalize to %q: name them distinctly", other, model, normalized)
		}
		seen[normalized] = model
	}
	return nil
}
