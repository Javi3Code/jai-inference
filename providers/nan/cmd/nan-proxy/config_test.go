package main

import (
	"strings"
	"testing"
	"time"
)

// TestSweepSettingsComeFromTheEnvironment: the sweep interval and the max
// idle are configurable through NAN_PROXY_* environment variables. The
// defaults are today's literals (10 minutes, 1 hour); a value that is set
// but unreadable or non-positive stops the process with a message naming
// the variable, never a silent fallback (audit #8 discipline).
func TestSweepSettingsComeFromTheEnvironment(t *testing.T) {
	isolateState(t)
	interval, maxIdle, err := sweepSettings()
	if err != nil {
		t.Fatalf("the defaults must resolve: %v", err)
	}
	if interval != 10*time.Minute || maxIdle != time.Hour {
		t.Fatalf("the defaults must be the historical literals, got %s / %s", interval, maxIdle)
	}

	t.Setenv("NAN_PROXY_SWEEP_INTERVAL", "30s")
	t.Setenv("NAN_PROXY_SWEEP_MAX_IDLE", "5m")
	interval, maxIdle, err = sweepSettings()
	if err != nil {
		t.Fatalf("the configured values must resolve: %v", err)
	}
	if interval != 30*time.Second || maxIdle != 5*time.Minute {
		t.Fatalf("the configured values must be honoured, got %s / %s", interval, maxIdle)
	}

	for _, bad := range []struct{ name, value string }{
		{"NAN_PROXY_SWEEP_INTERVAL", "0"},
		{"NAN_PROXY_SWEEP_INTERVAL", "-5s"},
		{"NAN_PROXY_SWEEP_INTERVAL", "soon"},
		{"NAN_PROXY_SWEEP_MAX_IDLE", "0"},
		{"NAN_PROXY_SWEEP_MAX_IDLE", "abc"},
	} {
		// A subtest scopes t.Setenv: the previous case's value must not leak
		// into the next one.
		t.Run(bad.name+"="+bad.value, func(t *testing.T) {
			isolateState(t)
			t.Setenv(bad.name, bad.value)
			_, _, err := sweepSettings()
			if err == nil || !strings.Contains(err.Error(), bad.name) {
				t.Fatalf("%s=%q must be refused by name, got %v", bad.name, bad.value, err)
			}
		})
	}
}

// TestCaptureLimitComesFromTheEnvironment: the telemetry capture bound is
// configurable through NAN_PROXY_CAPTURE_LIMIT. The default is today's
// literal (16 KiB); a value that is set but not a positive integer stops
// the process with a message naming the variable.
func TestCaptureLimitComesFromTheEnvironment(t *testing.T) {
	isolateState(t)
	limit, err := captureLimit()
	if err != nil {
		t.Fatalf("the default must resolve: %v", err)
	}
	if limit != 16*1024 {
		t.Fatalf("the default must be the historical literal, got %d", limit)
	}

	t.Setenv("NAN_PROXY_CAPTURE_LIMIT", "4096")
	limit, err = captureLimit()
	if err != nil || limit != 4096 {
		t.Fatalf("the configured value must be honoured, got %d (%v)", limit, err)
	}

	for _, bad := range []string{"0", "-1", "abc", "1.5"} {
		isolateState(t)
		t.Setenv("NAN_PROXY_CAPTURE_LIMIT", bad)
		_, err := captureLimit()
		if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_CAPTURE_LIMIT") {
			t.Fatalf("NAN_PROXY_CAPTURE_LIMIT=%q must be refused by name, got %v", bad, err)
		}
	}
}

// TestUsageLogMaxBytesRefusesASetButInvalidValue: the usage-log cap keeps
// its unset behaviour (0 = the package default), but a value that is set
// and invalid is refused with an actionable message instead of silently
// becoming the package default (audit #8).
func TestUsageLogMaxBytesRefusesASetButInvalidValue(t *testing.T) {
	isolateState(t)
	max, err := usageLogMaxBytes()
	if err != nil || max != 0 {
		t.Fatalf("unset must keep the package default (0), got %d (%v)", max, err)
	}

	t.Setenv("NAN_PROXY_USAGE_LOG_MAX_BYTES", "1024")
	max, err = usageLogMaxBytes()
	if err != nil || max != 1024 {
		t.Fatalf("the configured cap must be honoured, got %d (%v)", max, err)
	}

	for _, bad := range []string{"0", "-1", "abc", "1.5"} {
		isolateState(t)
		t.Setenv("NAN_PROXY_USAGE_LOG_MAX_BYTES", bad)
		_, err := usageLogMaxBytes()
		if err == nil || !strings.Contains(err.Error(), "NAN_PROXY_USAGE_LOG_MAX_BYTES") {
			t.Fatalf("NAN_PROXY_USAGE_LOG_MAX_BYTES=%q must be refused by name, got %v", bad, err)
		}
	}
}
