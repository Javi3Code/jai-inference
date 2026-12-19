package gates

import (
	"strings"
	"testing"
)

// artifactWithLimits wraps one gate's limits into a document the parser accepts, so the
// per-model validation is observed through the same path an operator's file
// travels.
func artifactWithLimits(limits string) string {
	return `{"schema":"jai-full-agent.gates/v1","gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":` + limits + `,"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1"}}]}`
}

// TestPerModelCapMustSubdivideTheDeclaredGate pins S2's uniform per-model cap
// through the rendered-artifact path: the cap is one positive integer applying
// to every model name, it must subdivide the declared maxConcurrent, and the
// shapes the model-agnostic contract removed — the old map form and the
// maxConcurrentUnlisted key — are refused by name with a message naming the
// new shape. Every refusal names the offender; the valid boundary (cap equal to
// maxConcurrent) parses.
func TestPerModelCapMustSubdivideTheDeclaredGate(t *testing.T) {
	cases := []struct {
		name   string
		limits string
		want   string
	}{
		{
			"a subdivision without the whole",
			`{"maxConcurrentPerModel":7}`,
			"without maxConcurrent",
		},
		{
			"a cap above the global gate",
			`{"maxConcurrent":5,"maxConcurrentPerModel":7}`,
			"above maxConcurrent 5",
		},
		{
			"a zero cap",
			`{"maxConcurrent":5,"maxConcurrentPerModel":0}`,
			"maxConcurrentPerModel must be >= 1",
		},
		{
			"a negative cap",
			`{"maxConcurrent":5,"maxConcurrentPerModel":-1}`,
			"maxConcurrentPerModel must be >= 1",
		},
		{
			"the old map form",
			`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3":2}}`,
			"as an object",
		},
		{
			"the removed key",
			`{"maxConcurrent":5,"maxConcurrentUnlisted":2}`,
			"maxConcurrentUnlisted",
		},
		{
			"a valid subdivision parses",
			`{"maxConcurrent":10,"maxConcurrentPerModel":6}`,
			"",
		},
		{
			"the cap equal to the whole is the boundary",
			`{"maxConcurrent":5,"maxConcurrentPerModel":5}`,
			"",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			doc, err := Parse([]byte(artifactWithLimits(tc.limits)))
			if tc.want == "" {
				if err != nil {
					t.Fatalf("a valid subdivision must parse: %v", err)
				}
				gate, ok := doc.For("nan")
				if !ok || gate.Limits.MaxConcurrentPerModel == nil || *gate.Limits.MaxConcurrentPerModel == 0 {
					t.Fatalf("the per-model cap must survive the parse: %+v", gate.Limits)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the defect must be refused by name (%q), got %v", tc.want, err)
			}
		})
	}

	t.Run("the removed-shape refusals name the new shape", func(t *testing.T) {
		_, err := Parse([]byte(artifactWithLimits(`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3":2}}`)))
		if err == nil {
			t.Fatal("the old map form must be refused")
		}
		for _, want := range []string{"maxConcurrentPerModel", "as an object", "maxConcurrentPerModel: <n>"} {
			if !strings.Contains(err.Error(), want) {
				t.Fatalf("the refusal must name %q and the new shape, got %q", want, err.Error())
			}
		}
		_, err = Parse([]byte(artifactWithLimits(`{"maxConcurrent":5,"maxConcurrentUnlisted":2}`)))
		if err == nil {
			t.Fatal("the removed key must be refused")
		}
		for _, want := range []string{"maxConcurrentUnlisted", "removed", "maxConcurrentPerModel: <n>"} {
			if !strings.Contains(err.Error(), want) {
				t.Fatalf("the refusal must name %q and the new shape, got %q", want, err.Error())
			}
		}
	})
}

// TestPerModelCapIsUniformAndModelAgnostic pins S2's core: the cap states a
// number, not model knowledge — no config field anywhere names a model, and the
// parsed limits carry no per-model map for the relay to read names from.
func TestPerModelCapIsUniformAndModelAgnostic(t *testing.T) {
	doc, err := Parse([]byte(artifactWithLimits(`{"maxConcurrent":7,"maxConcurrentPerModel":2}`)))
	if err != nil {
		t.Fatalf("a valid uniform cap must parse: %v", err)
	}
	gate, ok := doc.For("nan")
	if !ok {
		t.Fatal("the gate must resolve")
	}
	if gate.Limits.MaxConcurrentPerModel == nil || *gate.Limits.MaxConcurrentPerModel != 2 {
		t.Fatalf("the uniform cap must survive the parse, got %v", gate.Limits.MaxConcurrentPerModel)
	}
}
