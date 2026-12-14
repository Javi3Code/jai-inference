package gates

import (
	"strings"
	"testing"
)

// artifact wraps one gate's limits into a document the parser accepts, so the
// per-model validation is observed through the same path an operator's file
// travels.
func artifactWithLimits(limits string) string {
	return `{"schema":"jai-full-agent.gates/v1","gates":[{"id":"nan-limit","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":` + limits + `,"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1"}}]}`
}

func TestPerModelConcurrencyMustSubdivideTheDeclaredGate(t *testing.T) {
	cases := []struct {
		name   string
		limits string
		want   string
	}{
		{
			"a subdivision without the whole",
			`{"maxConcurrentPerModel":{"glm5.3":7}}`,
			"without maxConcurrent",
		},
		{
			"a sum above the global gate",
			`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3":7}}`,
			"sums to 7, above maxConcurrent 5",
		},
		{
			"a zero-sized pool",
			`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3":0}}`,
			"must be >= 1",
		},
		{
			"a valid subdivision parses",
			`{"maxConcurrent":10,"maxConcurrentPerModel":{"glm5.3":6,"glm5.4-flash":4}}`,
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
				if !ok || gate.Limits.MaxConcurrentPerModel["glm5.3"] != 6 {
					t.Fatalf("the per-model map must survive the parse: %+v", gate.Limits)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the defect must be refused by name (%q), got %v", tc.want, err)
			}
		})
	}
}
