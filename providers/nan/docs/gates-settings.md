# nan-limit gate settings hand-off

The `nan-limit` gate is rendered with `"limits": {}` today, and an unstated limit
is not metered: `internal/gates/gates.go` treats every nil limit field as "the
manifest did not state it" and never substitutes a default. As a result the
relay's slot pool, its per-caller RPM bucket and the slot TTL are all inactive
today — the relay forwards every request it is handed, with no concurrency
ceiling, no per-minute budget and no reclamation of slots held by a hung
upstream.

This document is a hand-off, not an edit: the gate artifact is rendered by the
platform, outside this repository, which never modifies it. The numbers below
are what the manifest should state; applying them means editing the manifest
in the platform repository and re-rendering.

There are two ways to put these numbers in force, and they are not exclusive:

- **Through the artifact (the intended change, blocked on that repository).**
  Render the block below into the `nan-limit` gate, as described in "Where the
  read-only side lives".
- **Through the relay's local override (available today, no artifact edit).**
  Start `nan-proxy` with `--limits <file>` pointing at the same block, which is
  what "Applying them today" below documents. This is how the numbers in this
  file become a running metered proxy while the render is still pending.

## Ready-to-paste limits block

Replace the empty `"limits": {}` of the `nan-limit` gate with:

```json
"limits": {
  "maxConcurrent": 7,
  "requestsPerMinute": 60,
  "slotTtlSecs": 600,
  "queueWaitMs": 30000,
  "maxQueued": 32,
  "maxConcurrentPerModel": {
    "glm5.3-flash": 3,
    "mimo-v2.6-flash": 2,
    "deepseek-v4-flash": 2
  }
}
```

Constraint from `internal/gates/gates.go` (`Limits.validate`): a
`maxConcurrentPerModel` map may only subdivide a stated `maxConcurrent` —
`maxConcurrent` must be present, every value must be >= 1, and the values must
not sum above `maxConcurrent`. `Parse` rejects the gate otherwise
("per-model concurrency sums to N, above maxConcurrent M"). `queueWaitMs` and
`maxQueued` are judged on a different rule — >= 0, because 0 is a meaningful
statement (instant refusal, no queueing) — and a negative value is refused at
startup and at SIGHUP reload exactly like the other numbers. They are also the
only fields with relay-side stated defaults (`queueWaitMs` 30000, `maxQueued`
32, from `relay.DefaultQueueWaitMs`/`relay.DefaultMaxQueued`): an unstated field
keeps that default, so the block above states them explicitly only to make the
wait visible. That is why the
block above fits the declared 7 slots instead of copying the API's per-model
caps verbatim: the NaN API caps each model individually (7 for the frontier
flash models, 5 for the others, per the official OpenAPI reference), but copying
`7` and `5` into one map would sum to 12 and be refused. The map is a **cap on
the models it names, not a reservation**: a model named in the map holds one
token of its own pool plus one queue token, while a model absent from it holds
only a queue token and falls to the shared global pool (`relay.acquireSlot`).
The global queue is the single hard bound, so the total forwarded at once never
exceeds `maxConcurrent`, and a refusal names the bound that refused — the model's
own pool (usage log `rejected: "concurrency:<model>"`) or the global queue
(`rejected: "concurrency"`). Adjust the map as routing changes, keeping the sum
within `maxConcurrent`.

**The map is configuration, not discovery.** The provider's `/v1/models`
response carries no rpm, concurrency or credit field to read a number from, so
no part of this map can be derived from it: the numbers come from the gate's
declaration or an operator's `--limits` override, and a change reaches a
running relay through a restart or a SIGHUP reload.

**Accepted consequence, stated plainly:** the map reserves nothing, so a burst
of unlisted traffic can occupy global capacity a named model needs. With the
block above (sum 7 of 7) an unlisted model runs whenever the global queue has
room, and up to 7 requests are in flight in total; when unlisted traffic has
filled those 7, a named model is refused by the global bound and the refusal
says `up to 7 requests may run at once`, never blaming its own pool. To cap a
model, name it in the map; on a premium plan (`maxConcurrent` 10) the map can be
widened accordingly, e.g. `{"glm5.3-flash": 5, "mimo-v2.6-flash": 2,
"deepseek-v4-flash": 2, "glm5.3": 1}`.

## Why each value

- `requestsPerMinute: 60` — the API's per-key ceiling: 60 requests per minute
  per API key, so metering at 60 keeps the relay from letting a caller spend
  the key's whole budget and eat upstream 429s.
- `maxConcurrent: 7` — the base plan's concurrency allowance (10 on premium);
  metering at the plan ceiling means the gate, not the upstream, is the wall.
- `slotTtlSecs: 600` — the rate limiter's `Slot::extend` is the supported way a
  legitimately long request keeps its capacity, so a long generation never
  depends on the TTL; the TTL only reclaims zombie slots from an upstream that
  never answers. 600 s is comfortably above the longest legitimate generation,
  so it never competes with real work.
- `maxConcurrentPerModel` — the API meters concurrency per model, so one model
  can be capped while the global queue still bounds the whole; each named model
  is capped at its value inside the same 7-slot queue — never a share on top of
  them — while a model absent from the map falls to the shared global pool and
  is bounded by `maxConcurrent` alone. The map reserves nothing, so a burst of
  unlisted traffic can occupy global capacity a named model needs, and a named
  model refused by the global bound says so.
- `queueWaitMs: 30000` — how long a request that finds its bound full may wait
  for a slot before the relay answers `429 concurrency_limit`. The user-facing
  defect this answers: several Pi clients overlapping on `deepseek-v4-flash`
  (capped at 2) saw the relay's own `429 concurrency_limit` at once and read it
  as the installation failing; the wait turns that instant refusal into a
  bounded queue. `0` keeps the old instant refusal.
- `maxQueued: 32` — how many requests may wait at once. A request arriving
  when the queue is full is refused at once with the same `429` shape. `0`
  means no queueing.

The wait only ever blocks the bounds a request needs — its model's cap when the
model is listed, and the global cap — and nothing is consumed while waiting: a
waiter blocked by its own model's cap never blocks a waiter for another model
whose bounds are satisfiable, admission among satisfiable waiters is in arrival
order, a client that leaves while queued leaves the queue without leaking a
slot, a rate token or a count, and the slot TTL applies only to admitted
requests. Every concurrency refusal — instant, queue-full or expired wait —
carries a `Retry-After` header (whole seconds, at least 1) next to the unchanged
`429` body, and `/metrics` exposes `nan_proxy_queued_total` for the requests
that had to wait at least once.

## Caller identity for the per-minute bucket (R12)

The per-caller RPM bucket is keyed on the caller's credential alone:
`internal/relay/relay.go` (`meteringKey`) hashes the `Authorization` header
value with SHA-256 and keys the bucket under `cred:<16 hex chars>` — a
fingerprint that is not reversible to the credential and never appears in
state, logs or telemetry beyond that fingerprint. No client-supplied
forwarding or correlation header (`X-Forwarded-For`, `Forwarded`,
`X-Request-Id`) and no body field takes part in the derivation: two different
`Authorization` values get independent budgets, and the same credential keeps
one budget no matter which forwarding headers accompany it. Without an
`Authorization` header the bucket falls back to the connection's remote
address (`ip:<host>` from `r.RemoteAddr`, the transport peer — not a
client-supplied header), so nothing that works today breaks. Pinned by
`TestForwardingHeadersNeverChangeThePerCallerBudget` in
`internal/relay/hardening_test.go`. This matches the adapter's identity
discipline (`rate-limiter-adapter/README.md`): keyed bucket keys must come
from an authenticated principal, never a raw client header.

## Applying them today: the relay's local limits override

The relay accepts one optional file that carries exactly the JSON above — the
same object a gate's `"limits"` field carries — so the block can be copied
without translation:

```bash
cd providers/nan
go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy

cat > <limits.json> <<'JSON'
{
  "maxConcurrent": 7,
  "requestsPerMinute": 60,
  "slotTtlSecs": 600,
  "maxConcurrentPerModel": {
    "glm5.3-flash": 3,
    "mimo-v2.6-flash": 2,
    "deepseek-v4-flash": 2
  }
}
JSON

./bin/nan-proxy --gates <gates.json> --limits <limits.json> --listen 127.0.0.1:8083
```

What the flag guarantees:

1. **Absent, nothing changes.** Without `--limits`, the gate's own empty
   `limits` object still decides and the relay meters nothing — the same four
   startup lines and the same admissions as before this flag existed.
2. **Field by field, never wholesale.** A field the file states wins; a field it
   omits keeps what the gate declared. That matters for
   `maxConcurrentPerModel`: it survives an override that only states the RPM,
   and only an explicit `"maxConcurrentPerModel": {}` replaces it with an empty
   map. Stating the whole block above therefore replaces every dimension, which
   is what "copy these numbers" should mean.
3. **The gate's rules, on the merged numbers.** Every stated number must be at
   least 1, every per-model pool at least 1, and the per-model values may not
   sum above `maxConcurrent`; an override that shrinks `maxConcurrent` below the
   gate's per-model sum is refused. Unknown fields are refused too, so a
   misspelt `maxConcurrency` stops the process instead of leaving concurrency
   unmetered. Every refusal names the file and the rule.
4. **Visible at startup.** The gate line keeps the gate's own declaration and a
   second line states what the merge produced, e.g.

   ```text
   nan-proxy: limits override /etc/nan-proxy/limits.json in force: ["maxConcurrent 7","requestsPerMinute 60/min","slotTtl 600s","queueWaitMs 30000ms","maxQueued 32","maxConcurrentPerModel {\"deepseek-v4-flash\":2,\"glm5.3-flash\":3,\"mimo-v2.6-flash\":2}"]
   ```

   The queue fields are always stated, stated defaults included: a gate that
   states no `queueWaitMs`/`maxQueued` shows `queueWaitMs 30000ms` and
   `maxQueued 32` on both lines, in that fixed order — after `slotTtl`, before
   the per-model map.
5. **Reloadable on SIGHUP, no restart.** `kill -HUP <pid>` re-reads the same
   source (the `--limits` file merged over the gate declaration captured at
   startup, or the gates artifact when no `--limits` is passed) and validates it
   with the same rules. A valid change applies without dropping the listener or
   in-flight requests — per-model entries removed become unlisted (shared global
   queue), entries added start enforcing, and a lowered `maxConcurrent` is never
   exceeded by a new admission while requests admitted under the old bound
   finish. An invalid file is refused: the running limits stay in force, one log
   line names the offending value, and the process keeps serving. One log line
   per reload states what changed or that nothing changed. SIGTERM and Interrupt
   keep their existing shutdown behaviour.

The override replaces nothing else: the gate, its `upstreamBaseUrl` and the
image budget are unaffected, and no credential or address is needed.
It is a local statement of numbers in this repository, not a second source of
truth — when the artifact is re-rendered, delete the file (or stop passing it)
so a stale local number cannot outlive the render.

`scripts/start.sh` and `scripts/install-gentle-shell.sh` both accept the
override, so neither launch path has to be started by hand or edited after the
fact:

- **Foreground (`scripts/start.sh`)** — pass `--limits <file>`, or export
  `NAN_PROXY_LIMITS=<file>`. The flag wins over the variable; with neither, the
  command line is exactly the one this script has always built (`--gates` and
  `--listen` only), so nothing changes for a launch with no override. A path
  that does not exist is refused before `exec`, naming the file and how to
  supply it: a typo must not start a relay the operator believes is metering.
- **launchd (`scripts/install-gentle-shell.sh`)** — pass `--limits <file>` to
  the installer. It copies the file beside the gates artifact and names the
  copy in `ProgramArguments`:

  | What | Value |
  | --- | --- |
  | copy destination | `~/ai_suite/configs/nan/limits.json` (override: `NAN_LIMITS_PATH`; default is the directory of the gates copy, `NAN_GATES_PATH`) |
  | job arguments | `--gates <gates copy> --limits <limits copy> --listen <addr>` |

  The copy is `install -m 644`, so the job never depends on a file the operator
  moves or edits afterwards. Without `--limits`, no `--limits` argument is
  written at all and the generated plist is byte-identical to the one this
  installer produced before the option existed. `--dry-run` reports both the
  copy and the plist argument it would write, and writes nothing.

  `--uninstall` removes the copy the job names — read from the plist before the
  plist is removed — and leaves a `limits.json` in that directory alone when the
  installed job does not name it, so a file a hand-written job still starts with
  is never deleted. The gates copy and the budget state file stay behind, as
  before.

  The plist is only written while it runs the binary the installer installs. A
  `com.javitxy.nan-proxy.plist` that runs something else is refused with the
  executable it runs and the commands to hand it over, and nothing is built,
  copied or started — the same ownership rule the omlx installer follows.

  Rotating the numbers means re-running the installer with the edited file: it
  replaces both copies and restarts the job. Alternatively, edit the installed
  limits copy and send the job a SIGHUP (`kill -HUP <pid>`): the relay
  re-validates the file, logs the change, and keeps serving without a restart;
  a malformed edit is refused and the previous limits stay in force.

## Where the read-only side lives

- Manifest source: lines 53-63 of the platform repository's manifest — the
  `nan-limit` gate entry, currently `"limits": {}` with the note that an empty
  limit means the dimension is not metered.
- Rendered artifact: `.gates/gates.json` in the platform repository (generated,
  never committed), read by the relay via `--gates`.
- Render command, run in the platform repository:

```bash
node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <path>
```

This document never edits that artifact. The change path is: edit the manifest
in the platform repository, re-render, restart the relay.

## Model allow-list note

The gate's `provider.models` today lists only `glm5.3`, `qwen3-embedding` and
`rerank`, so the zero-credit models `gemma4` and `qwen4-35b-a3b` cannot be
exercised through the gate — a request naming them is not part of the declared
surface. Add both to `providers[].models` of the `nan` provider in the platform
manifest (zero-credit per the NaN API reference recorded with the hardening
task). Also add `qwen3.6` — **UNVERIFIED**: the repository does not
record its zero-credit status, so confirm it against the live API before
relying on it as a free surface.

## Verification checklist

Both paths end in the same two observations: health, and metering. After the
manifest change and re-render, in order:

1. Re-render the artifact (in the platform repository):

   ```bash
   node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <gates.json>
   ```

2. Restart the relay against the new artifact (from `providers/nan`):

   ```bash
   go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy
   kill <old-pid>            # the relay is not a boot service; stop it by signal
   ./scripts/start.sh <gates.json> 127.0.0.1:8083
   ```

   The startup line must name the numbers in force and no longer list
   `unstated` for the concurrency, RPM or TTL dimensions.

   While the render is pending, the same observation is reached without
   touching the artifact — through either launch path:

   ```bash
   ./scripts/start.sh <gates.json> 127.0.0.1:8083 --limits <limits.json>
   bash scripts/install-gentle-shell.sh <gates.json> --limits <limits.json>
   ```

   The gate line keeps listing `unstated` (that is the artifact being honest
   about itself) and the next line states the override in force:
   `nan-proxy: limits override <limits.json> in force: ["maxConcurrent 7",
   "requestsPerMinute 60/min", "slotTtl 600s", ...]`.

3. Health: `curl -s http://127.0.0.1:8083/healthz` answers `{"ok":true}`.

4. Metrics: `curl -s http://127.0.0.1:8083/metrics` lists the counters
   (`nan_proxy_requests_total`, `nan_proxy_rejected_concurrency_total`,
   `nan_proxy_queued_total`, `nan_proxy_rejected_rate_total`, ...) at their
   post-restart values.

5. One cheap request through the gate, on a zero-credit model:

   ```bash
   curl -s http://127.0.0.1:8083/v1/chat/completions \
     -H "Authorization: Bearer $NAN_API_KEY" \
     -H "Content-Type: application/json" \
     -d '{"model":"gemma4","messages":[{"role":"user","content":"ping"}],"max_tokens":8}'
   ```

   A 200 with a completion proves the gate admitted and forwarded it;
   `/metrics` then shows `nan_proxy_requests_total` incremented.

## Resilience knobs

All three are environment variables of the relay process; unset takes each
knob's stated default — retries on (2 additional attempts), the 60 s header
wait, no bound on the request deadline — and a set-but-unreadable value stops
the process instead of falling back.

- `NAN_PROXY_RETRIES` (default `2`, on) — bounded retries per request, only
  for 429 and the 5xx range except 501/505, honouring the upstream
  `Retry-After` capped at 30 s in code, with one retry budget per client
  request; each attempt releases its concurrency slot before the wait and
  re-acquires it under the gates, and an exhausted budget is answered with the
  relay's own classified error (`upstream_error` on 502, `upstream_rate_limit`
  on 429), never the raw upstream body. `0` disables the retry path and
  restores the one-attempt behaviour. Trade-off: every retry adds latency and
  upstream load; the budget is what prevents retry amplification, so the
  number you set is the worst-case multiplier.
- `NAN_PROXY_RESPONSE_HEADER_TIMEOUT` (unset → the stated 60 s default,
  `relay.DefaultResponseHeaderTimeout`,
  `providers/nan/internal/relay/relay.go:165`; the env var overrides it) — how
  long to wait for the upstream's first response bytes. Trade-off: too short
  aborts slow first tokens on large prompts or long generations; too long lets
  a hung upstream hold a concurrency slot for that long — the stated default is
  what keeps the wait bounded without setting the knob, and a stream that
  starts headers promptly runs to its end however long it takes.
- `NAN_PROXY_REQUEST_TIMEOUT` (unset, unbounded) — a hard ceiling on the whole
  request, streaming included. Trade-off: it can kill a legitimately long
  stream mid-flight; the slot TTL already bounds how long a stalled upstream
  can hold capacity, so this knob only adds a second, stricter wall.

Recommendation for agentic use: the default `NAN_PROXY_RETRIES=2` already keeps
a transient 429/5xx from surfacing as a failed agent step (set `0` only to
restore the one-attempt behaviour), `NAN_PROXY_RESPONSE_HEADER_TIMEOUT=30s`
to catch hung upstreams early without cutting off slow starts, and leave
`NAN_PROXY_REQUEST_TIMEOUT` unset so long streams finish — the 600 s slot TTL
is the backstop for stalled upstreams. Values are Go duration strings
(`30s`, `2m`, ...).

## Local exercise without spending a credit

`scripts/fake-upstream.py` in this repository is a dependency-free stub of the
NaN API (chat JSON and SSE, `/v1/responses`, embeddings, rerank v1/v2, usage,
`/healthz`) plus sentinel-driven error shapes (429 + `Retry-After`, 402, 404,
500). Point a sandbox relay at it (`--gates` copy with
`upstreamBaseUrl: http://127.0.0.1:18083/v1`) to exercise the whole surface and
the resilience knobs without touching the real API.

## The daily model-list refresh, and what it costs the gate

The Pi model list is refreshed on a schedule, and that schedule is the one thing
in this document that is a cadence rather than a limit. It is installed by
`bash scripts/install-gentle-shell.sh <gates.json> --wire-pi`: the launchd agent
label is `com.javitxy.nan-model-sync` and it runs the installed copy of
`scripts/sync-models.sh` **daily at 04:17 local time**, in the machine's own time
zone. The plist carries no environment and no argument beyond `--models`: the
launcher's own default URL — the known NaN models endpoint
`https://api.nan.builders/v1/models` — applies. At run time the helper reads
`NAN_API_KEY` when that is set and otherwise the keychain item `NAN_KEY`
(`security find-generic-password -s NAN_KEY -w`), so no credential is on a
command line, in a plist or in a file this sync writes.
`providers.nan.apiKey` in `models.json` is never read as a credential, and a run
with no usable key is refused: the refusal names the `NAN_KEY` keychain item and
the unset `NAN_API_KEY`, and never prints the key.
The manual command is the same code path, documented in
`providers/nan/README.md` under "Refresh the Pi model list" and run from
`providers/nan`:

```bash
bash scripts/sync-models.sh --dry-run   # report the plan, write nothing
bash scripts/sync-models.sh             # update providers.nan.models
```

Where the numbers in this file meet that cadence:

- the refresh does not go through the relay at all. It reads
  `GET https://api.nan.builders/v1/models` directly with the keychain key,
  because the same call through the relay's `/v1/models` hop reproducibly
  answers HTTP 400 from the vendor while a direct call with the same key answers
  200. It therefore spends **none** of the caller's per-minute budget and holds
  **no** concurrency slot: at 04:17 it is one request against the vendor that
  this gate never sees, which is why nothing about the schedule needs a number
  and why it changes no per-model pool — the documented baseline above keeps
  `deepseek-v4-flash` at 2 and this job neither reads nor rewrites it
- the relay need not be running for the refresh: a relay that is down does not
  affect it. The endpoint is the destination either way, and a failed, empty or
  malformed discovery never empties the file: `providers.nan.models` keeps
  yesterday's list
- the refresh is not metered by this gate and does not alter it: it does not
  refresh or re-render this artifact, and it never writes to it. A gate change
  still means editing the platform manifest, re-rendering and re-running the
  installer
- the manual command is the same code path, so a schedule that needs checking is
  checked without waiting for 04:17: `bash scripts/sync-models.sh --dry-run`
  reports exactly what the next scheduled run would change. That run reads the
  endpoint directly too, and costs one request against the vendor rather than
  one of the relay's metered requests
