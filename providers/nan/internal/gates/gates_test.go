package gates

import (
	"fmt"
	"reflect"
	"strings"
	"sync"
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

// TestLimitsOverrideMergesFieldByField pins the one thing the local override
// must never do: drop a limit the gate declared. A stated field wins, an
// omitted field keeps the gate's value, and an explicitly empty per-model map
// is the only statement that clears it.
func TestLimitsOverrideMergesFieldByField(t *testing.T) {
	gate := Limits{MaxConcurrent: intPtr(5), RequestsPerMinute: intPtr(60), SlotTTLSecs: intPtr(300), MaxConcurrentPerModel: map[string]int{"glm5.3": 2}}

	cases := []struct {
		name     string
		override Limits
		want     Limits
	}{
		{
			"nothing stated changes nothing",
			Limits{},
			gate,
		},
		{
			"one stated field wins and the rest stay",
			Limits{RequestsPerMinute: intPtr(10)},
			Limits{MaxConcurrent: intPtr(5), RequestsPerMinute: intPtr(10), SlotTTLSecs: intPtr(300), MaxConcurrentPerModel: map[string]int{"glm5.3": 2}},
		},
		{
			"an explicit empty map clears the model pools",
			Limits{MaxConcurrentPerModel: map[string]int{}},
			Limits{MaxConcurrent: intPtr(5), RequestsPerMinute: intPtr(60), SlotTTLSecs: intPtr(300), MaxConcurrentPerModel: map[string]int{}},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			merged, err := gate.Override(tc.override, "/tmp/limits.json")
			if err != nil {
				t.Fatalf("a valid override must merge: %v", err)
			}
			if !reflect.DeepEqual(merged, tc.want) {
				t.Fatalf("merged limits are %+v, want %+v", merged, tc.want)
			}
		})
	}
}

// TestLimitsOverrideIsValidatedAgainstTheMergedNumbers: the override is judged
// by a rendered gate's rules, and it is judged on the numbers that come out of
// the merge — so shrinking maxConcurrent below a per-model sum the gate already
// declared is refused, not silently preferred.
func TestLimitsOverrideIsValidatedAgainstTheMergedNumbers(t *testing.T) {
	gate := Limits{MaxConcurrent: intPtr(5), MaxConcurrentPerModel: map[string]int{"glm5.3": 4}}
	for name, override := range map[string]Limits{
		"a whole below the gates subdivision": {MaxConcurrent: intPtr(2)},
		"a pool the whole cannot hold":        {MaxConcurrentPerModel: map[string]int{"glm5.3": 6}},
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := gate.Override(override, "/tmp/limits.json"); err == nil || !strings.Contains(err.Error(), "/tmp/limits.json") {
				t.Fatalf("the merged numbers must be refused by name, got %v", err)
			}
		})
	}
}

// TestParseLimitsRejectsWhatItCannotHonour: the file is typed by an operator,
// so a misspelt field is refused instead of silently leaving a dimension
// unmetered, and the file must hold exactly one limits object.
func TestParseLimitsRejectsWhatItCannotHonour(t *testing.T) {
	cases := map[string]struct{ raw, want string }{
		"a misspelt limit":  {`{"maxConcurrency":7}`, `unknown field "maxConcurrency"`},
		"a zero limit":      {`{"maxConcurrent":0}`, "must be >= 1"},
		"a zero pool":       {`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3":0}}`, "must be >= 1"},
		"trailing data":     {`{"maxConcurrent":5}{"maxConcurrent":5}`, "trailing data"},
		"not an object":     {`null`, "must be a JSON object"},
		"an empty file":     {"", "must be a JSON object"},
		"not JSON at all":   {`maxConcurrent=5`, "must be a JSON object"},
		"a list not object": {`[{"maxConcurrent":5}]`, "must be a JSON object"},
	}
	for name, tc := range cases {
		t.Run(name, func(t *testing.T) {
			_, err := ParseLimits([]byte(tc.raw), "/tmp/limits.json")
			if err == nil {
				t.Fatalf("%s must be rejected", name)
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the refusal must mention %q, got %q", tc.want, err.Error())
			}
		})
	}
}

func intPtr(value int) *int { return &value }

// TestQueueFieldsAreValidatedAndMerged pins the two queue limits the slot-queue
// feature adds (S4): 0 is a meaningful statement (instant refusal, no
// queueing) and is accepted, a negative value is an invalid config, and the
// fields layer exactly like the existing ones — field by field, validated on
// the merged numbers.
func TestQueueFieldsAreValidatedAndMerged(t *testing.T) {
	for name, tc := range map[string]struct{ raw, want string }{
		"a negative queueWaitMs": {`{"queueWaitMs":-1}`, "queueWaitMs must be >= 0"},
		"a negative maxQueued":   {`{"maxQueued":-2}`, "maxQueued must be >= 0"},
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := ParseLimits([]byte(tc.raw), "/tmp/limits.json"); err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the refusal must state the rule (%q), got %v", tc.want, err)
			}
		})
	}

	t.Run("stated zeros survive parsing", func(t *testing.T) {
		limits, err := ParseLimits([]byte(`{"queueWaitMs":0,"maxQueued":0}`), "/tmp/limits.json")
		if err != nil {
			t.Fatalf("stated zeros must parse: %v", err)
		}
		if limits.QueueWaitMs == nil || *limits.QueueWaitMs != 0 || limits.MaxQueued == nil || *limits.MaxQueued != 0 {
			t.Fatalf("the stated zeros must survive parsing, got %v / %v", limits.QueueWaitMs, limits.MaxQueued)
		}
	})

	t.Run("the fields merge field by field", func(t *testing.T) {
		gate := Limits{MaxConcurrent: intPtr(5), QueueWaitMs: intPtr(30000), MaxQueued: intPtr(32)}
		merged, err := gate.Override(Limits{QueueWaitMs: intPtr(1500)}, "/tmp/limits.json")
		if err != nil {
			t.Fatalf("a valid override must merge: %v", err)
		}
		if merged.QueueWaitMs == nil || *merged.QueueWaitMs != 1500 {
			t.Fatalf("the stated queueWaitMs must win, got %v", merged.QueueWaitMs)
		}
		if merged.MaxQueued == nil || *merged.MaxQueued != 32 {
			t.Fatalf("the omitted maxQueued must keep the gate's value, got %v", merged.MaxQueued)
		}
	})

	t.Run("a negative override is refused on the merged numbers", func(t *testing.T) {
		gate := Limits{MaxConcurrent: intPtr(5), QueueWaitMs: intPtr(30000)}
		if _, err := gate.Override(Limits{MaxQueued: intPtr(-1)}, "/tmp/limits.json"); err == nil || !strings.Contains(err.Error(), "maxQueued must be >= 0") {
			t.Fatalf("a negative override must be refused by the rule, got %v", err)
		}
	})
}

// TestMaxConcurrentUnlistedIsAdditiveAndValidated pins the new additive key of
// the strict unlisted-model policy (S2a/S4): absent is unstated, a stated value
// merges field by field like every other number, and a stated value below 1 —
// including an explicit 0, which would stall every unlisted model — is refused
// by name. There is no sentinel: 0 is refused, not reinterpreted.
func TestMaxConcurrentUnlistedIsAdditiveAndValidated(t *testing.T) {
	t.Run("an explicit zero is refused by name", func(t *testing.T) {
		_, err := ParseLimits([]byte(`{"maxConcurrent":5,"maxConcurrentUnlisted":0}`), "/tmp/limits.json")
		if err == nil || !strings.Contains(err.Error(), "maxConcurrentUnlisted must be >= 1") {
			t.Fatalf("a zero unlisted cap must be refused by name, got %v", err)
		}
	})
	t.Run("a negative value is refused by name", func(t *testing.T) {
		_, err := ParseLimits([]byte(`{"maxConcurrentUnlisted":-2}`), "/tmp/limits.json")
		if err == nil || !strings.Contains(err.Error(), "maxConcurrentUnlisted must be >= 1") {
			t.Fatalf("a negative unlisted cap must be refused by name, got %v", err)
		}
	})
	t.Run("a stated value merges field by field", func(t *testing.T) {
		gate := Limits{MaxConcurrent: intPtr(5), MaxConcurrentUnlisted: intPtr(3)}
		merged, err := gate.Override(Limits{MaxConcurrentUnlisted: intPtr(1)}, "/tmp/limits.json")
		if err != nil {
			t.Fatalf("a valid override must merge: %v", err)
		}
		if merged.MaxConcurrentUnlisted == nil || *merged.MaxConcurrentUnlisted != 1 {
			t.Fatalf("the stated value must win, got %v", merged.MaxConcurrentUnlisted)
		}
		if merged.MaxConcurrent == nil || *merged.MaxConcurrent != 5 {
			t.Fatalf("the omitted field must keep the gate's value, got %v", merged.MaxConcurrent)
		}
	})
	t.Run("an omitted value keeps the gate's", func(t *testing.T) {
		gate := Limits{MaxConcurrent: intPtr(5), MaxConcurrentUnlisted: intPtr(3)}
		merged, err := gate.Override(Limits{RequestsPerMinute: intPtr(10)}, "/tmp/limits.json")
		if err != nil {
			t.Fatalf("a valid override must merge: %v", err)
		}
		if merged.MaxConcurrentUnlisted == nil || *merged.MaxConcurrentUnlisted != 3 {
			t.Fatalf("the omitted value must keep the gate's, got %v", merged.MaxConcurrentUnlisted)
		}
	})
	t.Run("an artifact stating the key parses", func(t *testing.T) {
		gateJSON := `{"id":"nan-limit","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{"maxConcurrent":7,"maxConcurrentUnlisted":2},"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1","models":["glm5.3"]}}`
		doc, err := Parse(artifact(t, gateJSON))
		if err != nil {
			t.Fatalf("a stated maxConcurrentUnlisted must parse: %v", err)
		}
		gate, err := doc.Enforcing("nan")
		if err != nil {
			t.Fatalf("resolve: %v", err)
		}
		if gate.Limits.MaxConcurrentUnlisted == nil || *gate.Limits.MaxConcurrentUnlisted != 2 {
			t.Fatalf("the stated value must survive parsing, got %v", gate.Limits.MaxConcurrentUnlisted)
		}
	})
}

// TestNormalizeModelName pins the documented normalization the per-model lookup
// falls back to after an exact match: lowercase, trim, strip the provider
// prefix, and strip the known draft/version suffixes (draft, preview, latest,
// a date-like -YYYYMMDD, and a -v<digits> version marker). Strings only: it
// never invents or fetches model identities.
func TestNormalizeModelName(t *testing.T) {
	cases := map[string]string{
		"deepseek-v4-pro":                "deepseek-v4-pro",
		"DeepSeek-V4-Pro":                "deepseek-v4-pro",
		"  deepseek-v4-pro  ":            "deepseek-v4-pro",
		"nan/deepseek-v4-pro":            "deepseek-v4-pro",
		"NAN/DeepSeek-V4-Flash":          "deepseek-v4-flash",
		"deepseek-v4-flash-draft":        "deepseek-v4-flash",
		"glm5.3-flash-preview":           "glm5.3-flash",
		"mimo-v2.6-flash-latest":         "mimo-v2.6-flash",
		"deepseek-v4-pro-20250605":       "deepseek-v4-pro",
		"deepseek-v4-flash-v2":           "deepseek-v4-flash",
		"deepseek-v4-pro-draft-20250605": "deepseek-v4-pro",
		// A trailing segment that is not a known marker stays: the relay never
		// guesses model identities.
		"glm5.3-flash-2":   "glm5.3-flash-2",
		"deepseek-v4-pro2": "deepseek-v4-pro2",
		"unlisted-model":   "unlisted-model",
	}
	for name, want := range cases {
		if got := NormalizeModelName(name); got != want {
			t.Fatalf("NormalizeModelName(%q) = %q, want %q", name, got, want)
		}
	}
}

// referenceNormalizeModelName is the documented normalization recomputed per
// call — the pre-memoization implementation. The differential table below runs
// every case against it and against NormalizeModelName, so the memoization is
// pinned to the same output for every input on both sides of the change.
func referenceNormalizeModelName(name string) string {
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

// TestNormalizeModelNameMatchesTheDocumentedAlgorithm is the differential table
// (S4): every case the existing tests and the code's own comments name, plus
// the boundaries they imply, through repeated calls so the cache-hit and the
// cache-miss paths are both exercised. The memoized function must return the
// reference output for every input, every time.
func TestNormalizeModelNameMatchesTheDocumentedAlgorithm(t *testing.T) {
	cases := []string{
		// The cases TestNormalizeModelName pins.
		"deepseek-v4-pro",
		"DeepSeek-V4-Pro",
		"  deepseek-v4-pro  ",
		"nan/deepseek-v4-pro",
		"NAN/DeepSeek-V4-Flash",
		"deepseek-v4-flash-draft",
		"glm5.3-flash-preview",
		"mimo-v2.6-flash-latest",
		"deepseek-v4-pro-20250605",
		"deepseek-v4-flash-v2",
		"deepseek-v4-pro-draft-20250605",
		"glm5.3-flash-2",
		"deepseek-v4-pro2",
		"unlisted-model",
		// The case the function's own comment names: "x-draft-20250605"
		// normalizes like "x".
		"x-draft-20250605",
		"x",
		// Boundaries the algorithm implies: empty and blank input, the prefix
		// alone, marker-only names, stacked markers, date-then-version, a
		// version with too many digits, and a second nan/ prefix that survives.
		"",
		"   ",
		"nan/",
		"-draft",
		"-20250605",
		"a-latest-preview-draft",
		"a-20250605-v2",
		"a-v1234",
		"a-v1",
		"nan/nan/x",
		"NAN/NAN/X-DRAFT",
	}
	for _, name := range cases {
		want := referenceNormalizeModelName(name)
		// Repeated calls: the first misses the memo, the rest hit it.
		for call := 0; call < 3; call++ {
			if got := NormalizeModelName(name); got != want {
				t.Fatalf("NormalizeModelName(%q) = %q on call %d, want %q", name, got, call, want)
			}
		}
	}
}

// TestNormalizeModelNameIsConcurrencySafe hammers the memo from many goroutines
// at once: every call must return the reference output whatever the cache is
// doing, which the -race run watches closely.
func TestNormalizeModelNameIsConcurrencySafe(t *testing.T) {
	names := []string{
		"deepseek-v4-pro", "nan/deepseek-v4-pro", "DeepSeek-V4-Pro",
		"glm5.3-flash-preview", "x-draft-20250605", "unlisted-model", "",
	}
	var wg sync.WaitGroup
	for worker := 0; worker < 8; worker++ {
		wg.Add(1)
		go func(worker int) {
			defer wg.Done()
			for i := 0; i < 250; i++ {
				name := fmt.Sprintf("%s-%d", names[(worker+i)%len(names)], i%3)
				if got, want := NormalizeModelName(name), referenceNormalizeModelName(name); got != want {
					t.Errorf("concurrent NormalizeModelName(%q) = %q, want %q", name, got, want)
					return
				}
			}
		}(worker)
	}
	wg.Wait()
}

// TestNormalizeModelNameCacheIsBounded pins the memo's bound (S4): the cache
// is a fixed-size map — at most modelNameCacheLimit entries ever exist, and
// overflow resets the map instead of growing it, so unbounded unique model
// names cannot turn the memo into unbounded memory.
func TestNormalizeModelNameCacheIsBounded(t *testing.T) {
	for i := 0; i < modelNameCacheLimit+50; i++ {
		NormalizeModelName(fmt.Sprintf("model-%d", i))
	}
	modelNameCacheMu.Lock()
	size := len(modelNameCache)
	modelNameCacheMu.Unlock()
	if size > modelNameCacheLimit {
		t.Fatalf("the memo holds %d entries, bound is %d", size, modelNameCacheLimit)
	}
}

// TestPerModelNameCollisionsAreRefused: two distinct keys that normalize to the
// same model name would have to share one pool, so the map is refused with a
// named error instead of silently merged — in the override file and in a
// rendered artifact alike.
func TestPerModelNameCollisionsAreRefused(t *testing.T) {
	cases := map[string]struct{ raw, want string }{
		"a case-insensitive collision": {`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3-flash":2,"GLM5.3-FLASH":1}}`, "both normalize to"},
		"a provider-prefix collision":  {`{"maxConcurrent":5,"maxConcurrentPerModel":{"deepseek-v4-flash":2,"nan/deepseek-v4-flash":1}}`, "both normalize to"},
		"a draft-suffix collision":     {`{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3-flash":2,"glm5.3-flash-draft":1}}`, "both normalize to"},
		"a date-suffix collision":      {`{"maxConcurrent":5,"maxConcurrentPerModel":{"deepseek-v4-pro":2,"deepseek-v4-pro-20250605":1}}`, "both normalize to"},
	}
	for name, tc := range cases {
		t.Run(name, func(t *testing.T) {
			_, err := ParseLimits([]byte(tc.raw), "/tmp/limits.json")
			if err == nil {
				t.Fatalf("%s must be rejected", name)
			}
			if !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("the refusal must name the collision (%q), got %q", tc.want, err.Error())
			}
		})
	}

	t.Run("a rendered artifact is refused too", func(t *testing.T) {
		gateJSON := `{"id":"nan-limit","kind":"rate-limit","upstream":"nan","upstreamBaseUrl":"https://api.nan.builders/v1","proxy":{"id":"nan-proxy","baseUrl":"http://127.0.0.1:8083/v1"},"limits":{"maxConcurrent":5,"maxConcurrentPerModel":{"glm5.3-flash":2,"GLM5.3-FLASH":1}},"provider":{"id":"nan","baseUrl":"https://api.nan.builders/v1","models":["glm5.3"]}}`
		if _, err := Parse(artifact(t, gateJSON)); err == nil || !strings.Contains(err.Error(), "both normalize to") {
			t.Fatalf("a rendered artifact with colliding keys must be refused, got %v", err)
		}
	})
}

// TestIsRateLimitKind: the startup guard (T2) fires on the gate kinds that
// meter traffic. "rate-limit" is the kind the platform renders; "concurrency"
// is the same contract under the other name. Anything else — including an
// empty kind — is not a rate-limit kind and stays out of the guard's way.
func TestIsRateLimitKind(t *testing.T) {
	for _, kind := range []string{"rate-limit", "concurrency"} {
		if !IsRateLimitKind(kind) {
			t.Errorf("kind %q is a rate-limit kind: the guard must fire on it", kind)
		}
	}
	for _, kind := range []string{"", "budget", "audit", "Rate-Limit", "rate_limit"} {
		if IsRateLimitKind(kind) {
			t.Errorf("kind %q is not a rate-limit kind: the guard must not fire on it", kind)
		}
	}
}

// TestLimitsEmpty: Empty reports whether the limits object states nothing at
// all — the shape the startup guard refuses on a rate-limit gate. Every
// stated field, including the queue dimensions and an empty-but-present
// per-model map's absence, makes the object non-empty; the zero value and an
// explicitly empty per-model map are empty.
func TestLimitsEmpty(t *testing.T) {
	if !(Limits{}).Empty() {
		t.Error("the zero Limits must be empty")
	}
	if !(Limits{MaxConcurrentPerModel: map[string]int{}}).Empty() {
		t.Error("an empty per-model map states nothing: the limits are still empty")
	}
	one := 1
	zero := 0
	cases := map[string]func() Limits{
		"maxConcurrent":         func() Limits { return Limits{MaxConcurrent: &one} },
		"requestsPerMinute":     func() Limits { return Limits{RequestsPerMinute: &one} },
		"slotTtlSecs":           func() Limits { return Limits{SlotTTLSecs: &one} },
		"queueWaitMs":           func() Limits { return Limits{QueueWaitMs: &zero} },
		"maxQueued":             func() Limits { return Limits{MaxQueued: &zero} },
		"maxConcurrentUnlisted": func() Limits { return Limits{MaxConcurrentUnlisted: &one} },
		"maxConcurrentPerModel": func() Limits { return Limits{MaxConcurrentPerModel: map[string]int{"glm5.3": one}} },
	}
	for name, build := range cases {
		if build().Empty() {
			t.Errorf("limits stating %s are not empty", name)
		}
	}
}

// TestUnmeteredRefusalRefusesAnEnabledEmptyRateGate pins the startup guard (T2)
// as the named rule it is: an enforcing rate-limit/concurrency gate that states
// no limits and runs without a --limits override would serve unlimited
// concurrency, so the guard refuses it with the same named, actionable error
// the inline guard has always produced — the extraction changes no wording.
func TestUnmeteredRefusalRefusesAnEnabledEmptyRateGate(t *testing.T) {
	enforced := true
	for _, kind := range []string{"rate-limit", "concurrency"} {
		gate := Gate{ID: "nan-limit", Kind: kind, Enforced: &enforced, Limits: Limits{}}
		err := UnmeteredRefusal(gate, false)
		if err == nil {
			t.Fatalf("kind %q with empty limits must refuse startup: it would serve unlimited concurrency", kind)
		}
		for _, want := range []string{"nan-limit", "empty limits", "--limits", "manifest artifact"} {
			if !strings.Contains(err.Error(), want) {
				t.Fatalf("the refusal must name %q so the operator can act on it, got %q", want, err)
			}
		}
	}
}

// TestUnmeteredRefusalNeverRefusesADisabledGate is advisory 1: a gate the
// operator explicitly disabled (enforced: false) is never refused by the
// empty-limits guard whatever its limits say. The relay still answers such a
// gate with its own named refusal ("declared but not enforcing") — the guard
// naming "empty limits" there would name the wrong defect, and the guard's
// predicate alone (kind + Empty) matches a disabled gate, so the rule lives in
// the guard itself, not in the ordering of the checks around it.
func TestUnmeteredRefusalNeverRefusesADisabledGate(t *testing.T) {
	disabled := false
	for _, kind := range []string{"rate-limit", "concurrency"} {
		for name, limits := range map[string]Limits{
			"empty":    {},
			"stated":   {MaxConcurrent: intPtr(5)},
			"zero cap": {MaxConcurrentUnlisted: intPtr(0)},
		} {
			gate := Gate{ID: "nan-limit", Kind: kind, Enforced: &disabled, Limits: limits}
			if err := UnmeteredRefusal(gate, false); err != nil {
				t.Fatalf("kind %q with %s limits must never meet the guard on a disabled gate, got %v", kind, name, err)
			}
		}
	}
}

// TestUnmeteredRefusalNamesSetButInvalidMaxConcurrent is advisory 2: an
// explicit maxConcurrent below 1 is a set-but-invalid limit, refused by name —
// never as empty limits. Empty() cannot see it (a stated 0 is a statement, not
// an absence), so without this rule the operator would be sent to render
// limits into the manifest when the real defect is the number itself.
func TestUnmeteredRefusalNamesSetButInvalidMaxConcurrent(t *testing.T) {
	enforced := true
	for _, stated := range []int{0, -2} {
		gate := Gate{ID: "nan-limit", Kind: "rate-limit", Enforced: &enforced, Limits: Limits{MaxConcurrent: intPtr(stated)}}
		err := UnmeteredRefusal(gate, false)
		if err == nil {
			t.Fatalf("maxConcurrent %d must be refused by name, never passed through", stated)
		}
		for _, want := range []string{"nan-limit", "maxConcurrent", ">= 1", "set but invalid"} {
			if !strings.Contains(err.Error(), want) {
				t.Fatalf("the refusal must name %q so the operator can act on it, got %q", want, err)
			}
		}
		if strings.Contains(err.Error(), "empty limits") {
			t.Fatalf("a set-but-invalid number must never be reported as empty limits, got %q", err)
		}
	}
}

// TestUnmeteredRefusalStaysOutOfGatesItMustNotJudge pins the guard's additive
// contract: an explicit override states the numbers and wins, a gate that is
// not a rate-limit kind is out of the guard's way, and an enforcing gate with
// usable numbers starts as before.
func TestUnmeteredRefusalStaysOutOfGatesItMustNotJudge(t *testing.T) {
	enforced := true
	empty := Gate{ID: "nan-limit", Kind: "rate-limit", Enforced: &enforced, Limits: Limits{}}
	if err := UnmeteredRefusal(empty, true); err != nil {
		t.Errorf("an explicit override must win over the guard, got %v", err)
	}
	audit := Gate{ID: "nan-audit", Kind: "audit", Enforced: &enforced, Limits: Limits{}}
	if err := UnmeteredRefusal(audit, false); err != nil {
		t.Errorf("a non-rate-limit gate must never meet the guard, got %v", err)
	}
	metered := Gate{ID: "nan-limit", Kind: "rate-limit", Enforced: &enforced, Limits: Limits{MaxConcurrent: intPtr(5)}}
	if err := UnmeteredRefusal(metered, false); err != nil {
		t.Errorf("an enforcing gate with usable numbers must start as before, got %v", err)
	}
}
