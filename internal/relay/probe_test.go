package relay

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/Javi3Code/nan-proxy/internal/budget"
	"github.com/Javi3Code/nan-proxy/internal/gates"
)

// probeBoundary is a boundary no re-encoding would ever choose: seeing it, and
// everything around it, come out unchanged is the proof the stream was not
// rebuilt.
const probeBoundary = "----nanProxyProbeBoundary7Qz"

// largeEditBody builds a multipart edit well past the relay's 64 KiB peek
// window, with the declared count either before or after the bulk of the parts.
//
// The size is the point: the guard reads a bounded prefix to learn the count, so
// this is the shape in which a peek could either lose bytes or hide them.
func largeEditBody(declarationFirst bool) []byte {
	var body bytes.Buffer
	part := func(name, filename, value string) {
		body.WriteString("--" + probeBoundary + "\r\n")
		body.WriteString(`Content-Disposition: form-data; name="` + name + `"`)
		if filename != "" {
			body.WriteString(`; filename="` + filename + `"`)
		}
		body.WriteString("\r\n")
		if filename != "" {
			body.WriteString("Content-Type: image/png\r\n")
		}
		body.WriteString("\r\n")
		body.WriteString(value)
		body.WriteString("\r\n")
	}

	part("model", "", "flux-1")
	if declarationFirst {
		part("n", "", "3")
	}
	page := strings.Repeat("p", 200)
	for index := 0; index < 300; index++ {
		part("image[]", fmt.Sprintf("page-%03d.png", index), page)
	}
	if !declarationFirst {
		part("n", "", "3")
	}
	body.WriteString("--" + probeBoundary + "--\r\n")
	return body.Bytes()
}

// sendEdit posts one multipart edit through a relay with the given budget, and
// returns the answer, the bytes the upstream received and the state file.
func sendEdit(t *testing.T, body []byte, limits budget.Limits) (*httptest.ResponseRecorder, []byte, string) {
	t.Helper()
	var seen []byte
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seen, _ = io.ReadAll(r.Body)
		_, _ = w.Write([]byte(`{"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	t.Cleanup(upstream.Close)

	guard, statePath := guarding(t, limits)
	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	request := httptest.NewRequest(http.MethodPost, "/v1/images/edits", bytes.NewReader(body))
	request.Header.Set("Content-Type", "multipart/form-data; boundary="+probeBoundary)
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, request)
	return recorder, seen, statePath
}

// TestAnEditLargerThanThePeekWindowArrivesUnchangedAndDebitsItsCount proves the
// peek is invisible: the provider receives the whole stream byte for byte, and an
// early count is still the count that is debited.
func TestAnEditLargerThanThePeekWindowArrivesUnchangedAndDebitsItsCount(t *testing.T) {
	body := largeEditBody(true)
	if len(body) <= countPeekBytes {
		t.Fatalf("the probe must be larger than the %d-byte peek window, got %d bytes", countPeekBytes, len(body))
	}

	recorder, seen, statePath := sendEdit(t, body, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})

	if recorder.Code != http.StatusOK {
		t.Fatalf("the edit must be served, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if !bytes.Equal(seen, body) {
		t.Fatalf("a %d-byte edit must reach the upstream byte for byte, the upstream saw %d bytes", len(body), len(seen))
	}
	if got := budgetState(t, statePath).Images; got != 3 {
		t.Fatalf("the form declared three edits, the budget debited %d", got)
	}
}

// TestACountBeyondThePeekWindowIsMeteredAsOne pins the limitation the README
// states, so it cannot drift silently: what the guard cannot read it does not
// charge for, and it charges one image rather than guessing higher.
func TestACountBeyondThePeekWindowIsMeteredAsOne(t *testing.T) {
	body := largeEditBody(false)
	if bytes.Contains(body[:countPeekBytes], []byte(`name="n"`)) {
		t.Fatal("the probe must keep its declared count beyond the peek window")
	}

	recorder, seen, statePath := sendEdit(t, body, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})

	if recorder.Code != http.StatusOK {
		t.Fatalf("the edit must be served, got %d: %s", recorder.Code, recorder.Body.String())
	}
	if !bytes.Equal(seen, body) {
		t.Fatalf("the whole body must still reach the upstream, the upstream saw %d of %d bytes", len(seen), len(body))
	}
	if got := budgetState(t, statePath).Images; got != 1 {
		t.Fatalf("a count beyond the peek window is metered as one image, the budget debited %d", got)
	}
}

// TestAnUnwritableBudgetStateRefusesTheImageRequest is the guard's failure mode:
// a spend nobody can record is not forwarded, because a ceiling that silently
// stops counting is worse than a refusal.
func TestAnUnwritableBudgetStateRefusesTheImageRequest(t *testing.T) {
	var calls atomic.Int64
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		_, _ = w.Write([]byte(`{"data":[{"url":"https://example.invalid/a.png"}]}`))
	}))
	defer upstream.Close()

	guard, statePath := guarding(t, budget.Limits{ImagesPerMonth: 10, CreditsPerDay: 10})
	// A directory where the state file belongs: the atomic rename cannot land, so
	// the guard cannot record the spend.
	if err := os.MkdirAll(statePath, 0o700); err != nil {
		t.Fatalf("prepare an unwritable state path: %v", err)
	}

	target, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatalf("bad upstream url: %v", err)
	}
	server, err := New(Config{Gate: enforcing(gates.Limits{}), Upstream: target, Transport: upstream.Client().Transport, Budget: guard})
	if err != nil {
		t.Fatalf("relay refused a valid configuration: %v", err)
	}

	request := httptest.NewRequest(http.MethodPost, "/v1/images/generations", strings.NewReader(imageGenerationBody))
	request.Header.Set("Content-Type", "application/json")
	recorder := httptest.NewRecorder()
	server.ServeHTTP(recorder, request)

	if recorder.Code != http.StatusServiceUnavailable {
		t.Fatalf("an unrecordable spend must be refused with 503, got %d: %s", recorder.Code, recorder.Body.String())
	}
	var payload struct {
		Error struct {
			Code string `json:"code"`
		} `json:"error"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &payload); err != nil {
		t.Fatalf("the refusal must be JSON an OpenAI client parses: %v", err)
	}
	if payload.Error.Code != "budget_state_unavailable" {
		t.Fatalf("the code must name the budget state, got %q", payload.Error.Code)
	}
	if got := calls.Load(); got != 0 {
		t.Fatalf("the upstream was contacted %d times: an unrecordable spend must not be forwarded", got)
	}
	if got := server.Metrics.RejectedBudget.Load(); got != 1 {
		t.Fatalf("budget refusals counted = %d, want 1", got)
	}
	if info, err := os.Stat(statePath); err != nil || !info.IsDir() {
		t.Fatalf("the refusal must not have replaced the path, stat: %v %v", info, err)
	}
}
