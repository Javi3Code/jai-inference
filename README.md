# nan-proxy

A local relay that puts measured limits in front of the `nan` provider.

## What this is

The platform declares, in its manifest, which proxy meters which provider and
with what numbers. `scripts/render-gates.mjs` in `jai_full_agent` projects that
declaration into a `jai-full-agent.gates/v1` artifact, and this process reads
it and enforces it:

- `maxConcurrent` — how many requests may be in flight at once;
- `requestsPerMinute` — the per-caller budget, a token bucket refilled
  continuously;
- `slotTtlSecs` — the hard ceiling on a held slot, so an upstream that never
  answers cannot shrink capacity permanently.

It serves the OpenAI-compatible surface the provider exposes (`/v1/models`,
`/v1/chat/completions`, `/v1/embeddings`, and — with a budget guard in front —
`/v1/images/generations` and `/v1/images/edits`), forwards the request body byte
for byte, streams the response as it arrives, and answers a saturated request
with an OpenAI-shaped `429`.

## What this is not

- **Not a credential store.** The caller's own `Authorization` header is the
  only one the provider ever sees. Nothing is read from the environment, no key
  is written, and the artifact carries no secret to begin with.
- **Not a source of numbers.** Every gate limit comes from the artifact. An
  empty `limits` object means that dimension is not metered; this process never
  substitutes a default, and it refuses to start when no gate is in force. The
  one number it owns is the image budget, which is documented below and defaults
  deliberately low.
- **Not a tunnel.** Only the five routes above are proxied; anything else is a
  `404`.
- **Not a bridge between repositories.** It reads one generated file. It does
  not import, aggregate or know about the rest of the stack.

## Images have a budget, and it is the only number this process owns

Two image routes are proxied — `POST /v1/images/generations` (JSON) and
`POST /v1/images/edits` (`multipart/form-data`). Both are forwarded faithfully:
the JSON body is handed on byte for byte, the multipart stream is passed through
un-reencoded (the boundary and part headers arrive at the provider exactly as the
caller wrote them), and the caller's own `Authorization` travels unchanged and is
never logged.

What we do **not** know is what an image costs. The provider does not say whether
images are billed in credits, what the real monthly quota is, or what size limits
it applies. So the relay writes its own ceiling, keeps it on disk, and refuses
before it reaches the provider. The numbers are a guess chosen so that being
wrong is cheap: one refused image, never an invoice.

### The two limits

| Variable | Default | Semantics |
| --- | --- | --- |
| `NAN_PROXY_IMAGES_PER_MONTH` | `25` | Images accepted per calendar month (UTC). Each accepted image request debits the count it declares. |
| `NAN_PROXY_CREDITS_PER_DAY` | `10` | Credits spent per calendar day (UTC), where **each image is debited as one credit**. |

Both must be positive integers. A variable that is set but unreadable (a typo, a
zero, a negative) stops the process instead of falling back to a default nobody
chose. Both defaults are deliberately small for one reason: whether images
consume credits at all is unknown, so a day is where a runaway loop is caught and
a month is where a wrong assumption stays cheap.

The count that is debited is the `n` the request declares — a JSON field for
generations, a form field for edits — read from the first 64 KiB of the body
while the whole body is still forwarded unchanged. A body that declares no `n`,
or keeps it beyond that window, is metered as **one** image. Leave `n` at its
default and both limits are exactly what they say.

**The guard does not reconcile.** It meters the images a caller *declares* in the
request, not what the provider returns or bills. The response-side image count in
the usage log is telemetry only: nothing compares it to the debit, so a provider
that bills more or fewer images than were declared drifts from this ceiling
unnoticed.

### The refusal contract

An exhausted budget is evaluated **before** the provider is contacted, consumes
nothing, and answers:

- `429 Too Many Requests` with an OpenAI-shaped body,
- code `image_budget_exhausted` when the monthly image limit is the wall,
- code `credit_budget_exhausted` when the daily credit limit is the wall,
- and a `message` naming the limit reached and the numbers behind it, e.g.
  `"image budget exhausted: 25 of 25 images per calendar month already spent"`.

```json
{"error":{"message":"credit budget exhausted: 10 of 10 credits per day already spent",
          "type":"rate_limit_error","code":"credit_budget_exhausted"}}
```

The refusal is recorded in the usage log like every other one (same shape, with
`rejected` set to `image_budget` or `credit_budget`), and the provider never sees
the request. `/metrics` exposes `nan_proxy_rejected_budget_total`. No
`Retry-After` is sent: the next window is hours away and retrying now cannot
help.

If the state file cannot be written at all, the image request is refused with
`503 Service Unavailable` and code `budget_state_unavailable` instead of being
forwarded blind: a ceiling nobody can record is not a ceiling.

### When the budget runs out mid-month

Nothing else breaks: chat, embeddings and models keep flowing, and the relay
keeps answering `/healthz`. Images are refused with the contract above until the
calendar month turns, which happens without any intervention — the next image
request after 00:00 UTC on the first of the month opens a full budget by itself.
The daily credit budget works the same way at midnight UTC, so an exhausted day
usually recovers on its own long before the month does.

To raise a limit, change the environment variable and restart the relay: the
counters live in the state file, so a higher ceiling takes effect immediately
without refunding what was already spent. To genuinely reset a month, delete the
state file deliberately — that forgets the count, which is a decision, not
maintenance.

### The state file

| Variable | Default |
| --- | --- |
| `NAN_PROXY_BUDGET_STATE` | `$XDG_STATE_HOME/nan-proxy/budget.json`, or `~/.local/state/nan-proxy/budget.json` when `XDG_STATE_HOME` is unset |

Runtime state belongs in the state directory, never in the repository. One file
holds both windows:

```json
{"month":"2026-12","images":3,"day":"2026-12-07","credits":3}
```

Every write creates a temporary file in the same directory, syncs it, and renames
it over the state file, so a reader — or a crash — sees either the previous count
or the new one, never a truncated record. The file is only written when an
accepted request spends budget or the calendar moves; a refusal changes nothing.
The counters are guarded by one lock, so concurrent requests cannot both spend
the last image. A state file that exists but cannot be parsed is a **startup
error**: starting from zero would silently hand back a spent month.

## Running it in a sandbox

Never point this at your live installation or at the real API while developing:

```bash
# 1. Render the artifact somewhere disposable and use a throwaway port.
cd /Users/javitxy/workspaces/jai_full_agent
SANDBOX=$(mktemp -d)
node scripts/render-gates.mjs \
  --manifest platform/agents/ai-suite-orchestrator.json \
  --out "$SANDBOX/gates.json"

# 2. Start it against that copy. It refuses when the gate is declared but not
#    enforcing, which is the current state of nan-limit until this relay ships.
go run ./cmd/nan-proxy --gates "$SANDBOX/gates.json" --listen 127.0.0.1:18083

# 3. Talk to it, then check what it measured.
curl -s localhost:18083/healthz
curl -s localhost:18083/metrics
```

## Tests

```bash
go vet ./... && go test ./...
```

Tests never dial the real provider: every upstream is an `httptest` server, and
no test binds outside loopback. Budget state is kept in each test's own
`t.TempDir()`, so no test can spend an operator's real month.

## Operations

The relay is a foreground process that must be running **before** the platform
points the provider at it; a provider base URL that names a dead relay is a
provider that does not answer.

```bash
# Build once, from the repo root.
go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy   # bin/ is gitignored

# Render the artifact where you keep runtime state, then start.
# (In jai_full_agent: the file is generated, never committed.)
node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <gates.json>
./scripts/start.sh <gates.json> 127.0.0.1:8083

# What it says about itself.
curl -s localhost:8083/healthz
curl -s localhost:8083/metrics
```

The startup line names the gate, the upstream and the limits in force, lists
`unstated` for any dimension the manifest left empty, and states the image budget
with the state file it uses. Two refusals are deliberate: no `--gates` (the limits
come from the manifest, never a default) and a gate with `enforced: false` (intent
without a proxy is not a limit).

It is **not** a boot service: nothing here registers it with launchd, systemd or
a supervisor. If the machine restarts, the relay is down until an operator
starts it again — so flip a gate to `enforced: true` only when that is the
arrangement you want. To stop it, signal the `exec`ed process: `kill <pid>`.

Limits live in the artifact, not here: changing a number means editing the
manifest, re-rendering, and restarting the relay. The image budget is the
exception, because no artifact states it: it comes from the two environment
variables above, and the counters it writes are the only state this process keeps
between restarts.
