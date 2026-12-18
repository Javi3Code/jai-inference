package main

import (
	"bytes"
	"strings"
	"testing"
)

// TestStartupLineStatesTheDefaultHeaderWaitWhenUnset: with the variable unset
// the startup line states the finite default now in force, so an operator
// reading a start sees the bounded wait instead of an unbounded silence
// (S7/F2). An explicit value still states itself — the wiring test pins that
// case.
func TestStartupLineStatesTheDefaultHeaderWaitWhenUnset(t *testing.T) {
	isolateState(t)
	var out bytes.Buffer
	// A bad listen address keeps run from blocking: it fails after the
	// configuration resolves, which is enough to observe the line.
	_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
	if !strings.Contains(out.String(), "response-header-timeout unset (default ") {
		t.Fatalf("the startup line must state the default header wait when the variable is unset, got %q", out.String())
	}
}
