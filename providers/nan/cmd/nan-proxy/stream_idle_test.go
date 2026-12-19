package main

import (
	"bytes"
	"strings"
	"testing"
	"time"

	"github.com/Javi3Code/nan-proxy/internal/relay"
)

// TestStreamIdleTimeoutComesFromTheEnvironment: the streamed-answer idle
// bound is configurable through NAN_PROXY_STREAM_IDLE_TIMEOUT. Unset takes
// the stated default (300 s); 0 and the off family (off, false, no —
// case-insensitive) disable the bound explicitly; a value that is set but
// unreadable or negative stops the process with a message naming the
// variable, never a silent fallback (audit #8 discipline).
func TestStreamIdleTimeoutComesFromTheEnvironment(t *testing.T) {
	isolateState(t)
	idle, err := streamIdleTimeout()
	if err != nil || idle != relay.DefaultStreamIdleTimeout {
		t.Fatalf("unset must take the stated default %s, got %s (%v)", relay.DefaultStreamIdleTimeout, idle, err)
	}

	t.Setenv("NAN_PROXY_STREAM_IDLE_TIMEOUT", "90s")
	idle, err = streamIdleTimeout()
	if err != nil || idle != 90*time.Second {
		t.Fatalf("the configured value must be honoured, got %s (%v)", idle, err)
	}

	for _, off := range []string{"0", "0s", "off", "OFF", "false", "no", " 0 "} {
		t.Run("off="+off, func(t *testing.T) {
			isolateState(t)
			t.Setenv("NAN_PROXY_STREAM_IDLE_TIMEOUT", off)
			idle, err := streamIdleTimeout()
			if err != nil || idle != 0 {
				t.Fatalf("NAN_PROXY_STREAM_IDLE_TIMEOUT=%q must disable the bound, got %s (%v)", off, idle, err)
			}
		})
	}

	for _, bad := range []string{"abc", "-5s", "soon", "1.5"} {
		t.Run("bad="+bad, func(t *testing.T) {
			isolateState(t)
			t.Setenv("NAN_PROXY_STREAM_IDLE_TIMEOUT", bad)
			_, err := streamIdleTimeout()
			if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_STREAM_IDLE_TIMEOUT") {
				t.Fatalf("NAN_PROXY_STREAM_IDLE_TIMEOUT=%q must be refused by name, got %v", bad, err)
			}
		})
	}
}

// TestStartupLineStatesTheStreamIdleBound: the startup line states the idle
// bound in force next to the retries and the response-header-timeout — the
// stated default when unset, the configured value when set, and "disabled"
// when the operator turned the bound off explicitly.
func TestStartupLineStatesTheStreamIdleBound(t *testing.T) {
	cases := []struct {
		name  string
		value string
		want  string
	}{
		{"unset states the default", "", "stream-idle-timeout 5m0s"},
		{"configured states itself", "90s", "stream-idle-timeout 1m30s"},
		{"zero states disabled", "0", "stream-idle-timeout disabled"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			isolateState(t)
			if tc.value != "" {
				t.Setenv("NAN_PROXY_STREAM_IDLE_TIMEOUT", tc.value)
			}
			var out bytes.Buffer
			// A bad listen address keeps run from blocking: it fails after the
			// configuration resolves, which is enough to observe the line.
			_ = run([]string{"--gates", artifact(t, true), "--listen", "127.0.0.1:99999"}, &out)
			if !strings.Contains(out.String(), tc.want) {
				t.Fatalf("the startup line must state %q, got %q", tc.want, out.String())
			}
		})
	}
}
