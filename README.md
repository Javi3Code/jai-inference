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
`/v1/chat/completions`, `/v1/embeddings`), forwards the request body byte for
byte, streams the response as it arrives, and answers a saturated request with
an OpenAI-shaped `429`.

## What this is not

- **Not a credential store.** The caller's own `Authorization` header is the
  only one the provider ever sees. Nothing is read from the environment, no key
  is written, and the artifact carries no secret to begin with.
- **Not a source of numbers.** Every limit comes from the artifact. An empty
  `limits` object means that dimension is not metered; this process never
  substitutes a default, and it refuses to start when no gate is in force.
- **Not a tunnel.** Only the three routes above are proxied; anything else is a
  `404`.
- **Not a bridge between repositories.** It reads one generated file. It does
  not import, aggregate or know about the rest of the stack.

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
no test binds outside loopback.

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

The startup line names the gate, the upstream and the limits in force, and
lists `unstated` for any dimension the manifest left empty. Two refusals are
deliberate: no `--gates` (the limits come from the manifest, never a default)
and a gate with `enforced: false` (intent without a proxy is not a limit).

It is **not** a boot service: nothing here registers it with launchd, systemd or
a supervisor. If the machine restarts, the relay is down until an operator
starts it again — so flip a gate to `enforced: true` only when that is the
arrangement you want. To stop it, signal the `exec`ed process: `kill <pid>`.

Limits live in the artifact, not here: changing a number means editing the
manifest, re-rendering, and restarting the relay.
