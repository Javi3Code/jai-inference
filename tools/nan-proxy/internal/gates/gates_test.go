package gates

import (
	"strings"
	"testing"
)

// artifact renders the same shape the platform emits, so the tests fail if the
// relay and the generator ever disagree about the contract.
func artifact(t *testing.T, gates ...string) []byte {
	t.Helper()
	return []byte(`{"schema":"` + Schema + `","generatedFrom":{"manifest":"platform/agents/ai-suite-orchestrator.json","preset":"local-first"},"gates":[` + strings.Join(gates, ",") + `]}`)
}

const nanEnforcedFalse = `{"id":"nan-limit","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"https://api.nan.builders/v1","enforced":false,"proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{},"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1","models":["glm5.3"]}}`

const omlxEnforced = `{"id":"omlx-limit","kind":"rate-limit","upstream":"omlx","upstreamBaseUrl":"http://127.0.0.1:8000/v1","proxy":{"id":"omlx-client","baseUrl":"http://127.0.0.1:8082/v1"},"limits":{"maxConcurrent":5,"requestsPerMinute":60,"slotTtlSecs":300},"provider":{"id":"omlx","baseUrl":"http://127.0.0.1:8082/v1","models":["qwen3.6"]}}`

func TestParsesTheRealArtifactShape(t *testing.T) {
	doc, err := Parse(artifact(t, omlxEnforced, nanEnforcedFalse))
	if err != nil {
		t.Fatalf("the emitted artifact must parse: %v", err)
	}
	if doc.GeneratedFrom.Preset != "local-first" {
		t.Fatalf("generatedFrom is kept for diagnostics, got %q", doc.GeneratedFrom.Preset)
	}

	gate, err := doc.Enforcing("omlx")
	if err != nil {
		t.Fatalf("an enforcing gate must resolve: %v", err)
	}
	if gate.Limits.MaxConcurrent == nil || *gate.Limits.MaxConcurrent != 5 {
		t.Fatal("the measured concurrency limit must survive parsing")
	}
	if *gate.Limits.SlotTTLSecs != 300 {
		t.Fatal("the slot ttl must survive parsing")
	}
}

func TestAbsentEnforcedMeansEnforcing(t *testing.T) {
	withoutFlag := strings.Replace(omlxEnforced, `"enforced":true,`, "", 1)
	doc, err := Parse(artifact(t, withoutFlag))
	if err != nil {
		t.Fatalf("parse: %v", err)
	}
	if _, err := doc.Enforcing("omlx"); err != nil {
		t.Fatalf("a gate exists to meter, so absent enforced means enforcing: %v", err)
	}
}

func TestDeclaredButNotEnforcingIsNeverServed(t *testing.T) {
	doc, err := Parse(artifact(t, nanEnforcedFalse))
	if err != nil {
		t.Fatalf("parse: %v", err)
	}
	gate, ok := doc.For("nan")
	if !ok {
		t.Fatal("the gate is still declared, so For must find it")
	}
	if gate.Enforcing() {
		t.Fatal("enforced:false means the limits are not in force")
	}
	if _, err := doc.Enforcing("nan"); err == nil {
		t.Fatal("serving a not-enforcing upstream must fail loudly")
	} else if !strings.Contains(err.Error(), "declared but not enforcing") {
		t.Fatalf("the error must say what is missing, got %q", err)
	}
}

func TestEmptyLimitsAreHonouredNotDefaulted(t *testing.T) {
	doc, err := Parse(artifact(t, strings.Replace(nanEnforcedFalse, `"enforced":false`, `"enforced":true`, 1)))
	if err != nil {
		t.Fatalf("parse: %v", err)
	}
	gate, err := doc.Enforcing("nan")
	if err != nil {
		t.Fatalf("resolve: %v", err)
	}
	if gate.Limits.MaxConcurrent != nil || gate.Limits.RequestsPerMinute != nil || gate.Limits.SlotTTLSecs != nil {
		t.Fatal("an empty limits object must stay empty: never a number the manifest did not state")
	}
}

func TestRejectsWhatItCannotHonour(t *testing.T) {
	cases := map[string]struct{ artifact, want string }{
		"unknown schema": {
			artifact: `{"schema":"jai-full-agent.gates/v2","gates":[]}`,
			want:     "unsupported gates schema",
		},
		"duplicate upstream": {
			artifact: string(artifact(t, omlxEnforced, omlxEnforced)),
			want:     "both meter upstream",
		},
		"no proxy": {
			artifact: string(artifact(t, `{"id":"g","kind":"rate-limit","upstream":"nan","proxy":{"id":"p"},"limits":{}}`)),
			want:     "no proxy baseUrl",
		},
		"zero limit": {
			artifact: string(artifact(t, `{"id":"g","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"p","baseUrl":"http://127.0.0.1:1/v1"},"limits":{"maxConcurrent":0}}`)),
			want:     "must be >= 1",
		},
		"missing id": {
			artifact: string(artifact(t, `{"kind":"rate-limit","upstream":"nan","proxy":{"id":"p","baseUrl":"http://127.0.0.1:1/v1"},"limits":{}}`)),
			want:     "without id or upstream",
		},
	}
	for name, tc := range cases {
		t.Run(name, func(t *testing.T) {
			_, err := Parse([]byte(tc.artifact))
			if err == nil {
				t.Fatalf("%s must be rejected", name)
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("error must mention %q, got %q", tc.want, err.Error())
			}
		})
	}
}

func TestUngatedUpstreamSaysSo(t *testing.T) {
	doc, err := Parse(artifact(t, omlxEnforced))
	if err != nil {
		t.Fatalf("parse: %v", err)
	}
	if _, err := doc.Enforcing("nan"); err == nil || !strings.Contains(err.Error(), "no gate meters upstream nan") {
		t.Fatalf("an ungated upstream must be named, got %v", err)
	}
}

func TestAMeteringGateMustSayWhereItForwards(t *testing.T) {
	// Without this field the relay can only forward to the proxy address it was
	// given, which is itself.
	_, err := Parse([]byte(`{"schema":"` + Schema + `","gates":[{"id":"g","kind":"rate-limit","upstream":"nan","proxy":{"id":"p","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{}}]}`))
	if err == nil || !strings.Contains(err.Error(), "without upstreamBaseUrl") {
		t.Fatalf("a metering gate without a forward target must be rejected, got %v", err)
	}
}

func TestASelfProxyIsRejected(t *testing.T) {
	_, err := Parse([]byte(`{"schema":"` + Schema + `","gates":[{"id":"g","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"http://127.0.0.1:8083/v1","proxy":{"id":"p","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{}}]}`))
	if err == nil || !strings.Contains(err.Error(), "self-proxy") {
		t.Fatalf("forwarding to its own proxy must be rejected, got %v", err)
	}
}
