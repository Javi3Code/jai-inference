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
package gates

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
)

// Schema is the only artifact version this relay understands.
const Schema = "jai-full-agent.gates/v1"

// Limits are the measured numbers. A nil field is a limit the manifest did not
// state, and it is never replaced by a default here.
type Limits struct {
	MaxConcurrent     *int `json:"maxConcurrent,omitempty"`
	RequestsPerMinute *int `json:"requestsPerMinute,omitempty"`
	SlotTTLSecs       *int `json:"slotTtlSecs,omitempty"`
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
		if err := gate.Limits.validate(gate.ID); err != nil {
			return nil, err
		}
	}
	return &doc, nil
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

func (l Limits) validate(gateID string) error {
	for name, value := range map[string]*int{
		"maxConcurrent":     l.MaxConcurrent,
		"requestsPerMinute": l.RequestsPerMinute,
		"slotTtlSecs":       l.SlotTTLSecs,
	} {
		if value != nil && *value < 1 {
			return fmt.Errorf("gate %s limit %s must be >= 1, got %d", gateID, name, *value)
		}
	}
	return nil
}
