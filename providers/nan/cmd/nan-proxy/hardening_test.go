package main

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// TestRetriesAndTimeoutsAreWiredFromTheEnvironment: the knobs are configurable,
// a value that is set but unreadable stops the process, and the startup line
// states what is in force. Retries are disabled by default (audit-consolidation-4
// D2): unset takes the stated default of 0 additional attempts, and an explicit
// positive value enables the retry path (the idempotency gate stays the only
// path to retries when enabled).
func TestRetriesAndTimeoutsAreWiredFromTheEnvironment(t *testing.T) {
	cases := []struct {
		name    string
		vars    map[string]string
		wantErr string
		wantOut []string
	}{
		{
			name:    "unset takes the stated default",
			vars:    nil,
			wantOut: []string{"retries per request 0 (0 disables)", "response-header-timeout unset", "request-timeout unset"},
		},
		{
			name:    "configured values are stated",
			vars:    map[string]string{"NAN_PROXY_RETRIES": "2", "NAN_PROXY_RESPONSE_HEADER_TIMEOUT": "30s", "NAN_PROXY_REQUEST_TIMEOUT": "5m"},
			wantOut: []string{"retries per request 2", "response-header-timeout 30s", "request-timeout 5m0s"},
		},
		{
			name:    "an unreadable retry count stops the process",
			vars:    map[string]string{"NAN_PROXY_RETRIES": "abc"},
			wantErr: "NAN_PROXY_RETRIES",
		},
		{
			name:    "a negative retry count stops the process",
			vars:    map[string]string{"NAN_PROXY_RETRIES": "-1"},
			wantErr: "NAN_PROXY_RETRIES",
		},
		{
			name:    "an unreadable timeout stops the process",
			vars:    map[string]string{"NAN_PROXY_REQUEST_TIMEOUT": "soon"},
			wantErr: "NAN_PROXY_REQUEST_TIMEOUT",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			for name, value := range tc.vars {
				t.Setenv(name, value)
			}
			var out bytes.Buffer
			// A bad listen address keeps run from blocking: it fails after the
			// configuration resolves, which is enough to observe the line.
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("the configuration defect must stop the process by name (%q), got %v", tc.wantErr, err)
				}
				return
			}
			// The bad listen address still fails run after the startup line;
			// only the line itself is under observation here.
			for _, want := range tc.wantOut {
				if !strings.Contains(out.String(), want) {
					t.Fatalf("the startup line must state %q, got %q", want, out.String())
				}
			}
		})
	}
}

// TestPerModelConcurrencyIsStatedAtStartup: an operator reading the startup
// line can see the uniform per-model cap, in one deterministic form.
func TestPerModelConcurrencyIsStatedAtStartup(t *testing.T) {
	isolateState(t)
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"m","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":true,"upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{"maxConcurrent":10,"maxConcurrentPerModel":6},"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1"}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	var out bytes.Buffer
	_ = run([]string{"--gates", path, "--listen", "127.0.0.1:99999"}, &out)
	// The parts list is JSON-encoded into the startup line, so the cap travels
	// as one stated number next to the other numbers.
	if !strings.Contains(out.String(), `maxConcurrentPerModel 6`) {
		t.Fatalf("the startup line must state the per-model cap, got %q", out.String())
	}
	if strings.Contains(out.String(), `maxConcurrentPerModel {`) {
		t.Fatalf("the startup line must never state the removed map form, got %q", out.String())
	}
}

// TestPerModelCapAboveTheGlobalGateRefuseToStart: the relay refuses a per-model
// cap above the gate's own concurrency limit.
func TestPerModelCapAboveTheGlobalGateRefuseToStart(t *testing.T) {
	isolateState(t)
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"m","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":true,"upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{"maxConcurrent":2,"maxConcurrentPerModel":3},"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1"}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	var out bytes.Buffer
	err := run([]string{"--gates", path, "--listen", "127.0.0.1:99999"}, &out)
	if err == nil || !strings.Contains(err.Error(), "above maxConcurrent 2") {
		t.Fatalf("a per-model cap above the global gate must refuse to start, got %v", err)
	}
}
