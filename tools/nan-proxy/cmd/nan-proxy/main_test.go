package main

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// artifact writes a gates document shaped exactly like the platform's renderer
// emits, so the wiring tests fail if the contract drifts.
func artifact(t *testing.T, enforced bool) string {
	t.Helper()
	flag := "true"
	if !enforced {
		flag = "false"
	}
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"platform/agents/ai-suite-orchestrator.json","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":` + flag + `,"proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{"maxConcurrent":5,"requestsPerMinute":60,"slotTtlSecs":300},"upstreamBaseUrl":"https://api.nan.builders/v1","provider":{"id":"nan","baseUrl":"http://127.0.0.1:8083/v1","models":["glm5.3"]}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	return path
}

func TestRefusesToServeWithoutAGatePath(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run(nil, &out)
	if err == nil || !strings.Contains(err.Error(), "--gates is required") {
		t.Fatalf("the limits come from the manifest, so a missing path is fatal: %v", err)
	}
}

// isolateState keeps every test off the operator's real image budget: the state
// file belongs in the test's own temp dir, never in the home directory.
func isolateState(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "state", "budget.json")
	t.Setenv("NAN_PROXY_BUDGET_STATE", path)
	return path
}

func TestRefusesADeclaredButNotEnforcingGate(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run([]string{"--gates", artifact(t, false), "--listen", "127.0.0.1:0"}, &out)
	if err == nil {
		t.Fatal("serving a gate that is not enforcing would apply numbers nobody honours")
	}
	if !strings.Contains(err.Error(), "declared but not enforcing") {
		t.Fatalf("the refusal must name the gap, got %q", err)
	}
}

func TestRefusesAnUnknownProvider(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	err := run([]string{"--gates", artifact(t, true), "--provider", "omlx", "--listen", "127.0.0.1:0"}, &out)
	if err == nil || !strings.Contains(err.Error(), "no gate meters upstream omlx") {
		t.Fatalf("an upstream this artifact does not meter must be refused: %v", err)
	}
}

func TestStartupLineStatesWhichLimitsAreInForce(t *testing.T) {
	// A bad listen address keeps run from blocking: it fails after the gate
	// resolves, which is enough to observe the startup line.
	isolateState(t)
	var out bytes.Buffer
	_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
	line := out.String()
	for _, want := range []string{"nan-limit", "maxConcurrent 5", "requestsPerMinute 60/min", "slotTtl 300s"} {
		if !strings.Contains(line, want) {
			t.Fatalf("the startup line must state %q so an operator can see what is enforced, got %q", want, line)
		}
	}
}

func TestRefusesToForwardToItself(t *testing.T) {
	// The dangerous configuration is a gate whose forward target is the relay's
	// own listener: the artifact says so, so nothing binds and the test cannot
	// hang on a live server.
	body := `{"schema":"jai-full-agent.gates/v1","generatedFrom":{"manifest":"m","preset":"local-first"},"gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","enforced":true,"upstreamBaseUrl":"http://127.0.0.1:8083/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8084/v1"},"limits":{},"provider":{"id":"nan","baseUrl":"http://127.0.0.1:8083/v1","models":["glm5.3"]}}]}`
	path := filepath.Join(t.TempDir(), "gates.json")
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatalf("write artifact: %v", err)
	}
	var out bytes.Buffer
	err := run([]string{"--gates", path, "--listen", "127.0.0.1:8083"}, &out)
	if err == nil || !strings.Contains(err.Error(), "own listener") {
		t.Fatalf("a relay pointed at its own listener must refuse to start, got %v", err)
	}
}

// TestStartupLineStatesTheImageBudget makes the two limits visible to the
// operator, defaults included: a budget nobody can read off the startup line is
// a budget nobody checks.
func TestStartupLineStatesTheImageBudget(t *testing.T) {
	cases := []struct {
		name    string
		images  string
		credits string
		want    []string
	}{
		{"defaults", "", "", []string{"25 images/month", "10 credits/day"}},
		{"configured", "7", "3", []string{"7 images/month", "3 credits/day"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			statePath := isolateState(t)
			t.Setenv("NAN_PROXY_IMAGES_PER_MONTH", tc.images)
			t.Setenv("NAN_PROXY_CREDITS_PER_DAY", tc.credits)
			var out bytes.Buffer
			_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			for _, want := range tc.want {
				if !strings.Contains(out.String(), want) {
					t.Fatalf("the startup line must state %q, got %q", want, out.String())
				}
			}
			if !strings.Contains(out.String(), statePath) {
				t.Fatalf("the startup line must name the budget state file %q, got %q", statePath, out.String())
			}
		})
	}
}

// TestRefusesAnUnusableBudgetLimit: a limit is a stated number. A typo must stop
// the process, never fall back to a default the operator did not choose.
func TestRefusesAnUnusableBudgetLimit(t *testing.T) {
	cases := []struct {
		variable string
		value    string
	}{
		{"NAN_PROXY_IMAGES_PER_MONTH", "abc"},
		{"NAN_PROXY_IMAGES_PER_MONTH", "0"},
		{"NAN_PROXY_CREDITS_PER_DAY", "-2"},
	}
	for _, tc := range cases {
		t.Run(tc.variable+"="+tc.value, func(t *testing.T) {
			isolateState(t)
			t.Setenv(tc.variable, tc.value)
			var out bytes.Buffer
			err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if err == nil || !strings.Contains(err.Error(), tc.variable) {
				t.Fatalf("%s=%q must be refused by name, got %v", tc.variable, tc.value, err)
			}
		})
	}
}

// TestRefusesACorruptBudgetState keeps a spent month from being refunded by a
// damaged file: starting from zero would silently unspend it.
func TestRefusesACorruptBudgetState(t *testing.T) {
	statePath := isolateState(t)
	if err := os.MkdirAll(filepath.Dir(statePath), 0o700); err != nil {
		t.Fatalf("create the state dir: %v", err)
	}
	if err := os.WriteFile(statePath, []byte(`{"month":`), 0o600); err != nil {
		t.Fatalf("write a corrupt state file: %v", err)
	}
	var out bytes.Buffer
	err := run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
	if err == nil || !strings.Contains(err.Error(), statePath) {
		t.Fatalf("a corrupt budget state must be refused by name, got %v", err)
	}
}
