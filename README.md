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
