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
  "maxConcurrentPerModel": 4
}
```

Constraint from `internal/gates/gates.go` (`Limits.validate`): a
`maxConcurrentPerModel` is one uniform positive integer applying to every model
name — `maxConcurrent` must be present, the cap must be >= 1, and it must not
exceed `maxConcurrent`. `Parse` rejects the gate otherwise (a stated cap above
`maxConcurrent` is refused by name), and the removed shapes are refused too: a
stated `maxConcurrentUnlisted` ("the key is removed …") and a
`maxConcurrentPerModel` object ("stated as an object … the cap is one uniform
positive integer"). `queueWaitMs` and `maxQueued` are judged on a different rule
— >= 0, because 0 is a meaningful statement (instant refusal, no queueing) — and
a negative value is refused at startup and at SIGHUP reload exactly like the
other numbers. They are also the only fields with relay-side stated defaults
(`queueWaitMs` 30000, `maxQueued` 32, from
`relay.DefaultQueueWaitMs`/`relay.DefaultMaxQueued`): an unstated field keeps
that default, so the block above states them explicitly only to make the wait
visible. The cap is a **uniform cap on every model name, not a reservation**: a
request naming a model holds one token of that model's dynamically created bucket
plus one queue token, while a request naming no model holds only a queue token.
A model name that normalizes to empty — a bare provider prefix or marker — holds
only a queue token too, exactly like a request naming no model: it is never
counted in a bucket, so it never meets a per-model bound and can never leak one.
The global queue is the single hard bound, so the total forwarded at once never
exceeds `maxConcurrent`, and a refusal names the bound that refused — the
model's bucket (usage log `rejected: "concurrency:<normalized-model>"`) or the
global queue (`rejected: "concurrency"`). With no `maxConcurrentPerModel` stated,
every model is bounded by `maxConcurrent` alone.

**The cap is configuration, not discovery.** The provider's `/v1/models`
response carries no rpm, concurrency or credit field to read a number from, so
the cap cannot be derived from it: the number comes from the gate's declaration
or an operator's `--limits` override, and a change reaches a running relay
through a restart or a SIGHUP reload.

**Accepted consequence, stated plainly:** the cap reserves nothing, so a burst
of one model can occupy global capacity another model needs. With the block
above (cap 4 of 7) a single model can hold at most 4 of the 7 slots, and up to 7
requests are in flight in total; when the global queue has filled those 7, a
request for any model is refused by the global bound and the refusal says `up to
7 requests may run at once`, never blaming its own bucket. On a premium plan
(`maxConcurrent` 10) the cap can be raised accordingly, e.g. `6`.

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
- `maxConcurrentPerModel` — the API meters concurrency per model, so a uniform
  cap keeps one model from taking the whole queue while `maxConcurrent` still
  bounds the total; every model name is capped at this one value inside the same
  7-slot queue — never a share on top of it — and a request naming no model is
  bounded by `maxConcurrent` alone. The cap reserves nothing, so a burst of one
  model can occupy global capacity another model needs, and a model refused by
  the global bound says so.
- `queueWaitMs: 30000` — how long a request that finds its bound full may wait
  for a slot before the relay answers `429 concurrency_limit`. The user-facing
  defect this answers: several Pi clients overlapping on `deepseek-v4-flash`
  (capped at 2) saw the relay's own `429 concurrency_limit` at once and read it
  as the installation failing; the wait turns that instant refusal into a
  bounded queue. `0` keeps the old instant refusal.
- `maxQueued: 32` — how many requests may wait at once. A request arriving
  when the queue is full is refused at once with the same `429` shape. `0`
  means no queueing.

The wait only ever blocks the bounds a request needs — its model's bucket when a
model was named and a cap is in force, and the global cap — and nothing is
consumed while waiting: a waiter blocked by its own model's bucket never blocks a
waiter for another model whose bounds are satisfiable, admission among
satisfiable waiters is in arrival order, a client that leaves while queued leaves
the queue without leaking a slot, a rate token or a count, and the slot TTL
applies only to admitted requests. Every concurrency refusal — instant, queue-full or expired wait —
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
  "maxConcurrentPerModel": 4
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
   and stating one integer replaces the gate's cap. Stating the whole block above
   therefore replaces every dimension, which is what "copy these numbers" should
   mean.
3. **The gate's rules, on the merged numbers.** Every stated number must be at
   least 1, and a stated `maxConcurrentPerModel` may not exceed `maxConcurrent`;
   an override that shrinks `maxConcurrent` below the gate's cap is refused. The
   removed shapes are refused by name too: a stated `maxConcurrentUnlisted` and a
   `maxConcurrentPerModel` object. Unknown fields are refused too, so a
   misspelt `maxConcurrency` stops the process instead of leaving concurrency
   unmetered. Every refusal names the file and the rule.
4. **Visible at startup.** The gate line keeps the gate's own declaration and a
   second line states what the merge produced, e.g.

   ```text
   nan-proxy: limits override /etc/nan-proxy/limits.json in force: ["maxConcurrent 7","requestsPerMinute 60/min","slotTtl 600s","queueWaitMs 30000ms","maxQueued 32","maxConcurrentPerModel 4"]
   ```

   The queue fields are always stated, stated defaults included: a gate that
   states no `queueWaitMs`/`maxQueued` shows `queueWaitMs 30000ms` and
   `maxQueued 32` on both lines, in that fixed order — after `slotTtl`, before
   the per-model cap. An unstated cap states nothing about the dimension.
5. **Reloadable on SIGHUP, no restart.** `kill -HUP <pid>` re-reads the same
   source (the `--limits` file merged over the gate declaration captured at
   startup, or the gates artifact when no `--limits` is passed) and validates it
   with the same rules. A valid change applies without dropping the listener or
   in-flight requests — a reload that states no `maxConcurrentPerModel` leaves
   every model bounded by the global queue alone, a reload that states a cap
   starts enforcing immediately counting requests already in flight, and a
   lowered `maxConcurrent` is never exceeded by a new admission while requests
   admitted under the old bound finish. An invalid file is refused: the running
   limits stay in force, one log line names the offending value, and the process
   keeps serving. One log line per reload states what changed or that nothing
   changed. SIGTERM and Interrupt keep their existing shutdown behaviour.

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

All four are environment variables of the relay process; unset takes each
knob's stated default — retries off (0, disabled by default), the 60 s header
wait, no bound on the request deadline, the 300 s stream idle bound — and a
set-but-unreadable value stops the process instead of falling back.

- `NAN_PROXY_RETRIES` (default `0`, off — retries disabled by default,
  audit-consolidation-4 D2) — bounded retries per request, only
  for 429 and the 5xx range except 501/505, **and only when the inbound
  request carries a syntactically valid `Idempotency-Key` header** (present,
  non-empty, at most 255 bytes, every byte visible ASCII `0x21..0x7E` — no
  CR/LF, no control characters, no space). The header travels upstream
  unchanged and the relay verifies its presence and format only, never the
  upstream's idempotency semantics — the caller supplies the guarantee that
  the key identifies one operation. A request without a valid key is
  single-attempt even on a normally retryable failure, answered with the
  relay's own classified error naming the gate. Retries honour the upstream
  `Retry-After` capped at 30 s in code, with one retry budget per client
  request; each attempt releases its concurrency slot before the wait and
  re-acquires it under the gates, and an exhausted budget is answered with the
  relay's own classified error (`upstream_error` on 502, `upstream_rate_limit`
  on 429), never the raw upstream body. The default `0` disables the retry
  path; a positive value enables it, and the idempotency gate above stays the
  only path to retries when enabled. Trade-off: every retry adds latency and
  upstream load; the budget is what prevents retry amplification, so the
  number you set is the worst-case multiplier.
- `NAN_PROXY_RESPONSE_HEADER_TIMEOUT` (unset → the stated 60 s default,
  `relay.DefaultResponseHeaderTimeout`,
  `providers/nan/internal/relay/relay.go:181`; the env var overrides it) — how
  long to wait for the upstream's first response bytes. Trade-off: too short
  aborts slow first tokens on large prompts or long generations; too long lets
  a hung upstream hold a concurrency slot for that long — the stated default is
  what keeps the wait bounded without setting the knob, and a stream that
  starts headers promptly runs to its end however long it takes.
- `NAN_PROXY_REQUEST_TIMEOUT` (unset, unbounded) — a hard ceiling on the whole
  request, streaming included. Trade-off: it can kill a legitimately long
  stream mid-flight; the slot TTL already bounds how long a stalled upstream
  can hold capacity, so this knob only adds a second, stricter wall.
- `NAN_PROXY_STREAM_IDLE_TIMEOUT` (unset → 300 s default, `0`/off disables,
  set-but-invalid refused by name) — aborts a negotiated SSE stream that
  produces no byte. Trade-off: too short cuts off a legitimately silent
  stretch of a long generation; the default is what keeps a stalled stream
  bounded without setting the knob.

Recommendation for agentic use: retries are off by default
(`NAN_PROXY_RETRIES=0`) — enabling them is an explicit operational decision,
because a blind retry of a request the provider may have partially executed can
duplicate its effect on a metered provider. If you enable them, set
`NAN_PROXY_RETRIES=1` (or `2`): retries then apply only to requests that carry
a valid `Idempotency-Key`, and a request without one stays single-attempt by
design, `NAN_PROXY_RESPONSE_HEADER_TIMEOUT=30s`
to catch hung upstreams early without cutting off slow starts, and leave
`NAN_PROXY_REQUEST_TIMEOUT` unset so long streams finish — the 600 s slot TTL
is the backstop for stalled upstreams. Values are Go duration strings
(`30s`, `2m`, ...).

### What the installer forwards to the job

`scripts/install-gentle-shell.sh` forwards an explicit list of names — the four
knobs above plus `NAN_PROXY_BUDGET_STATE`, `NAN_PROXY_USAGE_LOG` and
`NAN_PROXY_METRICS_STATE`, and the whole loop-guard family
(`NAN_LOOP_GUARD_ENABLED`, `NAN_LOOP_GUARD_PROVIDER`,
`NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE`, `NAN_LOOP_GUARD_INJECT_PROMPT`,
the three repeat-signature variables, the four
burn-rate variables and the four no-progress variables) — into the job's
`EnvironmentVariables` when they are set in the installer's environment
(installer help, `install-gentle-shell.sh:246`):

- **Verbatim in the plist; the break prompt is the only value never printed.**
  A set value is XML-escaped into the plist and `plistlib`/`plutil` read the
  exact bytes back; the forwarding line prints variable names, never values.
  The install summary states the loop-guard enabled switch and the install
  paths (limits, usage log, metrics state); the break prompt value never
  appears in the installer's stdout or stderr.
- **Off stays off.** Unset stays unset: the loop guard is opt-in and the job
  behaves byte-identically to a build without it; an explicit off value
  (`0`, `false`, `no`, `off`) is forwarded too and the guard stays off. The
  install summary states the guard state (`loop guard: off (opt-in; …)` or
  `loop guard: enabled (…)`).
- **No arbitrary inheritance.** Only the listed names are forwarded: a relay
  variable outside the list (e.g. `NAN_PROXY_IMAGES_PER_MONTH`) never reaches
  the job, however it is set at install time.
- **Reinstall drops what you do not restate.** The plist is regenerated from
  the installer's environment on every run, so a reinstall without the
  variables produces a job without them — the relay's own defaults apply.
  Restate them to keep them; the same rule the `--limits` copy follows above.
- **The canary validates the values.** The candidate boots with the installer's
  environment, and the relay validates every `NAN_LOOP_GUARD_*` and
  `NAN_PROXY_STREAM_IDLE_TIMEOUT` value before anything binds — a
  set-but-invalid value stops the install at the canary, before the live job
  is touched.

Pinned by `scripts/tests/limits-wiring.sh` (the pass-through section): the
family and the stream idle bound reach the job verbatim beside the two
installer defaults, the defaults are the only entries with no knob set, off
values forward verbatim, unlisted variables never leak, XML metacharacters
round-trip, values are never printed, a reinstall replaces changed values, and
the help names the families.

## Local exercise without spending a credit

`scripts/fake-upstream.py` in this repository is a dependency-free stub of the
NaN API (chat JSON and SSE, `/v1/responses`, embeddings, rerank v1/v2, usage,
`/healthz`) plus sentinel-driven error shapes (429 + `Retry-After`, 402, 404,
500). Point a sandbox relay at it (`--gates` copy with
`upstreamBaseUrl: http://127.0.0.1:18083/v1`) to exercise the whole surface and
the resilience knobs without touching the real API. Exercising a retry means
carrying a valid `Idempotency-Key` header: a sentinel error (429/500) on a
request without one is answered with the relay's own classified error in a
single attempt, by design.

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
  and why it changes no per-model cap — the documented baseline above keeps one
  uniform cap and this job neither reads nor rewrites it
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
