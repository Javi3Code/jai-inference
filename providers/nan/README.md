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
  answers cannot shrink capacity permanently;
- `maxConcurrentPerModel` — an optional per-model subdivision of
  `maxConcurrent`, never extra capacity on top of it (see below).

It serves the OpenAI-compatible surface the provider exposes (`/v1/models`,
`/v1/chat/completions`, `/v1/embeddings`, `/v1/responses`, `/v1/usage`, and —
with a budget guard in front — `/v1/images/generations` and `/v1/images/edits`),
forwards the request body byte for byte, streams the response as it arrives, and
answers a saturated request with an OpenAI-shaped `429`.

`/v1/responses` is the reasoning-effort surface and `/v1/usage` the usage
query; both are passed through byte for byte and gated like every other route
(`/v1/usage` carries its own 30 rpm budget upstream). `GET /v1/models/{id}` is
deliberately not served: the provider's API does not expose single-model
retrieval, so proxying it would tunnel a route that always answers 404.

## What this is not

- **Not a credential store.** The caller's own `Authorization` header is the
  only one the provider ever sees. Nothing is read from the environment, no key
  is written, and the artifact carries no secret to begin with.
- **Not a source of numbers.** Every gate limit comes from the artifact. An
  empty `limits` object means that dimension is not metered; this process never
  substitutes a default, and it refuses to start when no gate is in force. The
  one number it owns is the image budget, which is documented below and defaults
  deliberately low. The one stated exception is an operator's own `--limits`
  file, described in the next sections: an explicit, validated statement of
  numbers, never a default invented for a limit the artifact left empty.
- **Not a tunnel.** Only the routes above are proxied; anything else is a
  `404`.
- **Not a bridge between repositories.** It reads one generated file. It does
  not import, aggregate or know about the rest of the stack.

## Per-model concurrency

Upstream meters concurrency **per model** (7 base / 10 premium on the frontier
flash models, 5 on the others), while the gate's `maxConcurrent` is one global
number. An optional `maxConcurrentPerModel` map in the artifact is a **cap on
the models it names**, never a reservation and never extra capacity on top of
the whole:

- The global queue (`maxConcurrent`) is the single hard bound: every request —
  whether it names a model in the map or not — holds one queue token and gives
  it back when it finishes, so the total number of requests forwarded upstream
  never exceeds `maxConcurrent`, the vendor's per-key ceiling, whatever the map
  says.
- A request naming a model in the map **also** holds one token of that model's
  own pool, so the model never runs more than its cap at once. It gives both
  tokens back when it finishes.
- A request for a model absent from the map — or one whose body names no
  readable model — holds only a queue token and falls to the **shared global
  pool**. It is never refused for lack of a share, because the map reserves
  nothing.

**A burst of unlisted traffic can therefore occupy global capacity a named model
needs.** The map caps the models it names; it does not protect them from the
rest of the queue. With the live numbers (`maxConcurrent: 7` and
`{"glm5.3-flash": 3, "mimo-v2.6-flash": 2, "deepseek-v4-flash": 2}`, which sum
to 7) an unlisted model still runs whenever the global queue has room, up to 7
requests in flight in total; when unlisted traffic has filled those 7, a
`glm5.3-flash` request is refused by the global bound and the refusal says so.

A refusal names the bound that refused — a named model refused by the global
queue reads as the global bound, not as its own pool — and it carries that
distinction into telemetry. It never queues: a spent bound answers `429`
immediately and refunds the caller's rate token.

| Constraint | Message | Usage-log `rejected` |
| --- | --- | --- |
| the model's own pool is full | `up to N concurrent requests for model M` | `concurrency:<model>` |
| the global queue is full (with or without a per-model map) | `up to N requests may run at once` | `concurrency` |

The map may only subdivide what the gate declares, so the relay refuses to
start when a value is below 1, when `maxConcurrent` is not stated, or when the
values sum above `maxConcurrent`. The model is read from a bounded 16 KiB peek
of the request body — the same peek-and-rewrap contract the image budget uses —
never from a second full body read.

## Limits in force: the artifact, and one optional local override

The artifact is the source of the numbers this relay enforces. While the
platform still renders `"limits": {}` for `nan-limit` — that render lives in
`jai_full_agent`, which this repository never edits — the relay can be given
one local override instead of waiting for it:

```bash
./bin/nan-proxy --gates <gates.json> --limits <limits.json> --listen 127.0.0.1:8083
```

`--limits` names a JSON file carrying exactly the object a gate's `"limits"`
field carries, so the numbers in `docs/gates-settings.md` can be copied without
translation:

```json
{
  "maxConcurrent": 7,
  "requestsPerMinute": 60,
  "slotTtlSecs": 600,
  "maxConcurrentPerModel": {
    "glm5.3-flash": 3,
    "mimo-v2.6-flash": 2,
    "deepseek-v4-flash": 1,
    "glm5.3": 1
  }
}
```

That map caps four models inside `maxConcurrent` 7 and reserves nothing, so any
model not named there still runs whenever the global queue has room; see
[Per-model concurrency](#per-model-concurrency).

How it behaves:

- **Absent, nothing changes.** No `--limits` means the gate's own declaration
  is the only thing that meters, including the empty declaration that meters
  nothing today: the same requests are admitted and refused, and the startup
  report is byte for byte the same four lines as before.
- **Field by field.** A field the override states wins; a field it omits keeps
  what the gate declared. The per-model map is the one place where absent and
  empty differ: omitting `maxConcurrentPerModel` keeps the gate's model pools,
  while stating `"maxConcurrentPerModel": {}` replaces them with an empty map
  and returns every model to the global pool.
- **Validated before binding, by the gate's own rules.** Every stated number
  must be at least 1, every per-model pool at least 1, and a per-model map may
  only subdivide a stated `maxConcurrent` without summing above it — judged on
  the numbers that come out of the merge, so an override that shrinks
  `maxConcurrent` below the gate's per-model sum is refused rather than
  silently preferred. Unknown fields are rejected here, unlike in the generated
  artifact: this file is typed by an operator, so a misspelt `maxConcurrency`
  stops the process instead of leaving the dimension unmetered. The refusal
  names the file and the rule.
- **Stated at startup.** The gate line keeps the gate's own declaration and a
  second line states the numbers that came out of the merge, so the two can
  never be confused:

  ```text
  nan-proxy: 127.0.0.1:8083 → api.nan.builders under gate nan-limit (["maxConcurrent unstated",...])
  nan-proxy: limits override /etc/nan-proxy/limits.json in force: ["maxConcurrent 7","requestsPerMinute 60/min","slotTtl 600s","maxConcurrentPerModel {...}"]
  ```
- **Reloadable on SIGHUP, no restart.** `kill -HUP <pid>` re-reads the limits
  source the relay was started with: the `--limits` file merged over the gate
  declaration captured at startup, or the gates artifact itself when no
  `--limits` file is used. The file goes through the same validation as startup;
  an invalid file is refused, the running limits stay in force, and one log line
  names the offending value. A valid change applies without dropping the
  listener or in-flight requests, and one log line states what changed (or that
  nothing changed). Entries removed from `maxConcurrentPerModel` return that
  model to the shared global queue and entries added start enforcing. Reducing
  `maxConcurrent` (or a per-model cap) below the number of requests already in
  flight honours those requests to completion and refuses new admissions on that
  bound until the in-flight count falls below the new cap, so the new bound is
  never exceeded by an admission under it. A changed `requestsPerMinute` installs
  a fresh per-caller bucket set at the new budget; unchanged numbers keep the
  existing buckets. SIGTERM and Interrupt still stop the relay exactly as before.

| Gate `limits` | `--limits` file | In force |
| --- | --- | --- |
| empty | empty | nothing is metered (today's behaviour) |
| `{"maxConcurrent":7}` | `{"requestsPerMinute":60}` | both limits, merged |
| `{"maxConcurrentPerModel":{"glm5.3":2}}` + `maxConcurrent` | `{"requestsPerMinute":60}` | the model pool survives |
| `{"maxConcurrentPerModel":{"glm5.3":2}}` + `maxConcurrent` | `{"maxConcurrentPerModel":{}}` | the model pool is replaced, every model uses the global pool |

The override never edits the artifact, never replaces the gate, and never
carries a credential or an address: it states limits only.

Both launch paths carry the override. `scripts/start.sh` accepts `--limits
<file>` or `NAN_PROXY_LIMITS` (the flag wins) and checks the file before exec;
with neither, its invocation is unchanged. The installer accepts `--limits
<file>`, copies the file beside the gates artifact and names it in the job's
`ProgramArguments`; `--dry-run` reports the copy. See the installer table
below for the destination and `NAN_LIMITS_PATH`.

## Rate limiting is keyed on the credential, not the address

The provider meters 60 requests per minute **per API key**, so the relay's
per-minute bucket is keyed on the caller's `Authorization` header: a short
SHA-256 fingerprint (16 hex chars) that is not reversible to the credential and
never appears in state, logs or telemetry beyond that fingerprint. The usage
log records the key under the neutral `caller` field (`cred:<fingerprint>`, or
`ip:<address>` when no credential travelled). Without an `Authorization` header
the caller's address is the only identity available and the bucket falls back
to it, so nothing that works today breaks.

A request the relay refuses — for concurrency or for budget — does not spend
the caller's rate budget: the token is refunded on refusal.

## Retries are opt-in, and never amplify

Retries are **disabled by default**: one client request means one attempt,
exactly as before. `NAN_PROXY_RETRIES=<n>` enables up to `n` additional attempts
per request, under one rule set:

- retry **only** `429` and `5xx` (which covers `524`); never `400`, `401`,
  `402`, `403`, `404` or any other `4xx`;
- honour an upstream `Retry-After` header, in seconds or as an HTTP-date,
  capped at 30 seconds; the cap is fixed in code, not configurable, so a
  provider cannot hold a retry hostage;
- when the header is absent or unreadable, wait a capped exponential backoff
  (250 ms base, 2 s cap) with full jitter;
- retry only a request whose body the relay still holds: with retries on, the
  body is buffered up to 1 MiB so every attempt gets a fresh reader over the
  same bytes. A body beyond that bound is forwarded byte for byte but never
  retried — a consumed body is never resent from a saved prefix alone;
- **one retry budget per client request, never per hop**: the budget guard is
  debited once, before the first attempt, and a retry never re-admits it.

Upstream error answers are never rewritten: a `429` or `5xx` that survives the
retry budget reaches the caller with its status, envelope and `code` intact.

## Timeouts

Both are opt-in; unset keeps today's behaviour (no bound beyond the slot TTL).

| Variable | Default | Semantics |
| --- | --- | --- |
| `NAN_PROXY_RESPONSE_HEADER_TIMEOUT` | unset | Bounds the time from sending a request to receiving response headers, on the relay's own transport. A hung upstream cannot hold a slot until the TTL fires. |
| `NAN_PROXY_REQUEST_TIMEOUT` | unset | Overall deadline for one forwarded request, applied through its context. |

A value that is set but unreadable stops the process, like every other stated
limit. When a client leaves early, a small bounded amount (8 KiB) of the
response body is drained before the connection closes, so keep-alive survives.

## The upstream hop negotiates HTTP/2

The relay's own transport forces HTTP/2 (`ForceAttemptHTTP2: true`) because a
hand-built `http.Transport` does not inherit it from `http.DefaultTransport` and
downgrades to HTTP/1.1, the hop on which the provider's models endpoint
reproducibly answered `400` while the same request over HTTP/2 answered `200`;
a caller-supplied `Transport` is used as given and owns its own protocol.

## Errors answer in the OpenAI shape, typed by status

Relay-generated errors keep the `code` that names the exact limit or failure
(`rate_limit_exceeded`, `concurrency_limit`, `image_budget_exhausted`,
`unknown_path`, …), and the `type` now follows the status: `429` is
`rate_limit_error`, any other `4xx` is `invalid_request_error`, and `5xx` is
`server_error`. Consumers that branch on `code` are unaffected. Upstream error
bodies are passed through untouched.

When an upstream read fails **after** the status headers were already sent, the
caller still receives the truncated stream (no invented SSE error frame), and
the failure is made visible: the usage record carries `stream_interrupted: true`
and `upstream_error: true`, `/metrics` exposes
`nan_proxy_stream_interrupted_total`, and one low-level log line names the path
and status — never headers, credentials or bodies.

Hop-by-hop headers (`Connection`, `Keep-Alive`, `Transfer-Encoding`,
`Proxy-Authenticate`, `Proxy-Authorization`, `TE`, `Trailer`, `Upgrade`, and the
names a `Connection` header lists) are filtered when upstream response headers
are copied to the caller: they describe one transport-level connection the relay
does not own.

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

## The usage log records upstream prompt-cache hits

An OpenAI-compatible answer may report how much of the prompt the upstream
served from its own prompt cache as `usage.prompt_tokens_details.cached_tokens`
— the field pi-ai exposes as `cacheRead`. The relay already forwarded that body
byte for byte; the usage log now keeps the number too, as `cached_tokens` on the
same record as `prompt_tokens` and `completion_tokens`. It is a **subset** of
`prompt_tokens`, never an addition to it: a record with 120 prompt and 64 cached
tokens still bills 120 prompt tokens, so a hit rate is
`cached_tokens / prompt_tokens` and summing the two would double-count. The
count comes from the same bounded 16 KiB tail as the other token numbers, the
last occurrence in a stream wins, and it is absent — never zero — when the
answer did not report it, so a missing field means "not said", not "cache miss".

Nothing is cached by this proxy: there is no local response cache, no lookup and
no eviction, and `cached_tokens` is only the upstream's own report travelling
through. A bare top-level `cached_tokens`, such as the one a `/v1/usage`
document carries, is never attributed to a generation record.

## Metrics

`/metrics` exposes one line per fact. Every counter is a total since the
process started.

| Metric | Counts |
| --- | --- |
| `nan_proxy_requests_total` | requests that reached a served route (refusals included) |
| `nan_proxy_rejected_concurrency_total` | requests refused because every slot was held |
| `nan_proxy_rejected_rate_total` | requests refused by the per-caller per-minute budget |
| `nan_proxy_rejected_budget_total` | image requests refused by the image budget |
| `nan_proxy_upstream_transport_failures_total` | forwarded attempts the upstream never answered |
| `nan_proxy_upstream_error_responses_total` | forwarded attempts answered with `429` or any `5xx` |
| `nan_proxy_stream_interrupted_total` | responses whose stream died after the status headers were sent with a live request context |
| `nan_proxy_stream_client_left_total` | responses whose stream ended because the caller left before the body did |

### The two upstream-failure counters, and why they are separate

An unanswered request and an answered error are different facts, and neither
counter may stand in for the other:

- **`nan_proxy_upstream_transport_failures_total`** increments exactly once
  per forwarded attempt that got no upstream response at all: connection
  refused, DNS failure, a request timeout. An answered status is never
  counted here, whatever the status was.
- **`nan_proxy_upstream_error_responses_total`** increments once per
  forwarded attempt whose response was `429` or any `5xx` — the statuses the
  retry path treats as retryable or failed. It counts responses, not client
  requests: with `NAN_PROXY_RETRIES` on, a retried attempt that also answered
  `5xx` adds one more. **It does not count `402` or `404`** — those are
  terminal by design, a final answer from the provider (insufficient balance,
  model not found), not upstream distress, and no other non-retryable `4xx`
  either.

A transport failure does not increment the response counter (there was no
response to count), and an error response does not increment the transport
counter (the upstream answered). A dashboard watching for upstream distress
watches `nan_proxy_upstream_error_responses_total`; a dashboard watching for
connectivity problems watches `nan_proxy_upstream_transport_failures_total`;
an alert that means "the upstream is unhealthy either way" sums both.

**Rename note.** An earlier build exposed a single
`nan_proxy_upstream_failures_total` that only ever moved on transport errors,
despite a name that promised more — a silent under-report of exactly the
`429`/`5xx` distress it appeared to cover. It is gone, not aliased: the name
was recently introduced and misleading from day one, so re-publishing it would
bring back the misreading this split exists to remove. Consumers scraping the
old name must move to the two new ones.

### What `nan_proxy_stream_interrupted_total` counts

The counter moves when the upstream read fails after the status headers were
already sent **and the caller's request context is still live**: the caller
received a truncated stream, and the failure is made visible there (plus one
warn line and the usage record) instead of being invented as an SSE error
frame. The two answer-based counters stay at zero: the upstream did answer,
and the answered status was not `429`/`5xx`. Only a read failure with a live
request context counts: the read-failure path checks the request context
first, so a departing client is never counted as upstream distress. A relay
request timeout is the relay's own deadline, not a departure, and a read
failure under it still counts.

`nan_proxy_stream_client_left_total` is the counterpart: it moves once per
response whose stream ended because the caller left before the body did,
at either boundary — a failed write to the caller, or an upstream read that
failed after the caller's request context was already cancelled. A departure
is never an interruption and never moves either answer-based counter; the
two stream counters never move for the same response.

Verified behaviour (`internal/relay` tests, real sockets): an upstream that
aborts the connection mid-stream increments `nan_proxy_stream_interrupted_total`
exactly once. A client that leaves while the relay has bytes to write fails at
the write boundary and is counted only as a client left. A client that leaves
while the relay is waiting on an idle upstream read cancels the request
context, the body read fails for a reason other than `EOF`, and the read-failure
path classifies it as a client left: `nan_proxy_stream_client_left_total`
moves once, `nan_proxy_stream_interrupted_total` stays at zero, and no warn
line is logged — the upstream did nothing wrong, the caller stopped wanting
the answer.

## Running it in a sandbox

Never point this at your live installation or at the real API while developing:

```bash
# 1. Render the artifact somewhere disposable and use a throwaway port.
cd "$HOME/workspaces/jai_full_agent"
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

## Refresh the Pi model list

Pi's `providers.nan` block carries a model list, and the metered provider adds
and retires models. One command reads the list the documented NaN models
endpoint serves — `GET https://api.nan.builders/v1/models` — with the keychain
key, and rewrites only `providers.nan.models`:

```bash
bash scripts/sync-models.sh --dry-run   # report the plan, write nothing
bash scripts/sync-models.sh             # update the provider's model list
bash scripts/sync-models.sh --allow-empty  # accept an empty list on purpose
```

The refresh reads the vendor endpoint directly, not the local relay: the same
call through the relay's `/v1/models` hop reproducibly answers HTTP 400 from the
vendor, while a direct call with the same key answers 200. The relay is not
involved, so it need not be running for a refresh. When it runs without a human
typing it — at install, at a launchd load, at 04:17 — is
[its own section](#when-the-model-list-refreshes) below.

What it guarantees:

- only `providers.nan.models` is rewritten; every other provider, every other
  key of the nan block and the file's key order keep their values, and top-level
  keys are untouched
- a model the endpoint still serves keeps every field it already has: `name`,
  `reasoning`, `cost`, `contextWindow`, `maxTokens`, `input` and anything hand
  written are the user's curation and are never replaced, not even when the
  endpoint contradicts them. A field the entry does **not** have is filled from
  the endpoint's metadata for that model; see
  [What an existing model gains](#what-an-existing-model-gains)
- every run states what it would change: `added:` for a model the endpoint
  published that the file did not have, `filled:` for an existing entry that
  gained an absent field, `removed:` for a model it retired. `--dry-run` prints
  the same plan and writes nothing
- a model the endpoint publishes that the file did not have is derived from that
  entry alone, from values the endpoint states plus the conservative floor for a
  number it does not state: see
  [What a newly discovered model carries](#what-a-newly-discovered-model-carries)
- the credential comes from the macOS keychain, never from the file: see
  [The credential](#the-credential) below
- a byte-identical result means no write at all, so repeated runs are no-ops
- the previous file is copied once to `models.json.bak.<timestamp>-<microseconds>`
  before a change
- the write is atomic (`mkstemp` + `fsync` + `os.replace` in the target's own
  directory, then the directory itself is flushed), keeps the original file mode,
  and follows a symlinked target instead of replacing the link

### What a newly discovered model carries

The endpoint publishes richer metadata than `id` and `display_name`, so a model
this refresh adds is derived from the fields the endpoint states about it — plus
the conservative floor for a number it does not state, and nothing else. The
mapping is closed; every other vendor field is dropped:

| Vendor field | Pi field | Rule |
| --- | --- | --- |
| `display_name`, else `name`, else `id` | `name` | the first non-blank string the entry carries, else the id |
| `supports_vision` | `input` | `true` gives `["text", "image"]`, `false` gives `["text"]`; absent leaves the field out |
| `context_window`, else `max_input_tokens` | `contextWindow` | the first positive integer the vendor states, minus `max_output_tokens` when `max_tokens_semantics` is exactly `"total"` (never below that cap); `128000` when the vendor states no positive window |
| `max_output_tokens` | `maxTokens` | a positive integer only; `4096` when the vendor states none |
| `supports_reasoning` | `reasoning` | the stated boolean, which is the shape the curated entries already use |

`max_tokens_semantics: "total"` means the output cap counts inside the context
window, so the catalog publishes the stated window minus the stated output cap,
never below that cap. Only a stated string equal to `total` triggers the
subtraction; an absent field or any other value keeps the stated window as it
is. A model whose vendor entry states no positive window or output cap gets the
conservative floor of `128000` tokens of window and `4096` of output — a floor
for an unstated number, not a measurement — and a stated value is never
overridden.

**Curated fields win; only absent ones are filled.** A field a model entry
already has is the user's and is copied through untouched, in your own key order:
the vendor cannot overwrite `name`, `reasoning`, `cost`, `contextWindow`,
`maxTokens`, `input` or any hand-written field, even when it contradicts them.
A field the entry does **not** have is filled from the mapping above — the same
mapping, and the same guard on what the endpoint states. That is what keeps an
entry an earlier refresh created as `{"id": …, "name": …}` from staying half
described: the next refresh adds `input`, `contextWindow`, `maxTokens` and
`reasoning`, and no `cost`, `mode` or tool flag, because the mapping never
produces those. A field the endpoint does not state stays absent either way,
with one stated exception: an unstated window or output cap falls to the
conservative floor of `128000` and `4096` (a floor, not a measurement), never
overriding a stated value. Absence of metadata stays absence, never a guessed
capability. The list order is the endpoint's, and a stale entry is removed.

What is deliberately **not** derived, and why:

| Vendor field | Why it is dropped |
| --- | --- |
| `cost` | the endpoint publishes no price; a number nobody stated is invented |
| `mode` | Pi's model entry has no mode field |
| `function_calling_endpoints`, `supports_function_calling`, `supports_json_object`, `supports_response_schema`, `supports_tool_choice`, `supports_parallel_function_calling` | Pi always offers tools and no model field says a model refuses them; mapping these would need a field with different semantics |
| `supports_mid_conversation_system` | Pi's `compat.supportsMidConvoSystemMessages` means the same thing, but it is a request-shaping override outside this mapping, so it is not written |
| `reasoning_effort_levels`, `supports_none_reasoning_effort` | Pi's `thinkingLevelMap` maps Pi's own levels to provider values; the endpoint is not stated to use those level names, so no level is mapped and `reasoning` carries only the boolean |
| `supports_audio_input` | Pi's `input` vocabulary is `"text"` and `"image"` only — the exact enumeration of Pi's own `models.schema.json` — so an audio capability has no field to live in |
| `created`, `object`, `owned_by` | envelope fields of the vendor document, not model capabilities or numbers Pi consumes |

If Pi later grows a field for one of these, adding it is one line in
`scripts/sync_models.py`'s `derived_entry` and one row here.

### What an existing model gains

An entry the endpoint still serves is enriched rather than rebuilt, one field at
a time, and the rule for each field is simply whether the entry already has it:

| In the entry | Vendor states it | Result |
| --- | --- | --- |
| present | anything, even a contradiction | the curated value, unchanged and in its own position |
| absent | a value the mapping derives | the derived value, appended after the curated keys |
| absent | nothing | still absent (except an unstated `contextWindow` or `maxTokens`, which take the conservative floor) |

Only these fields are ever filled, in this order, and only when absent: `name`
(the vendor display name, else the id), `input`, `contextWindow`, `maxTokens`,
`reasoning`. An unstated `contextWindow` or `maxTokens` fills with the
conservative floor above, just as it does for a newly discovered model. The key order of the entry is therefore the user's keys first and
those filled fields after them, which makes the result a function of the entry
and the vendor record: a second run over the same list appends nothing, writes
nothing and leaves the file byte-identical. A run states the entries it enriched
on its own `filled:` line, beside `added:` and `removed:`; `--dry-run` prints the
same plan and touches no file.

### What it refuses instead of guessing

Nothing is written on any of these paths, and the file stays byte-identical:

- a model list that is empty, silent, malformed, or answered with any status
  other than `200`. A silent body is a malfunction, not an empty catalog, so
  `--allow-empty` deliberately does not cover it; it covers only the endpoint
  reporting zero models
- a `models.json` that cannot be merged safely: missing, unreadable, invalid
  JSON, not a JSON object, a non-object `providers` key, or no `providers.nan`
  block at all (nothing is created: the block is the installer's artifact, so run
  the installer with `--wire-pi` first)
- a model-list URL that is neither a loopback host nor the known NaN models
  endpoint `https://api.nan.builders/v1/models`. The endpoint match is exact —
  `https`, `api.nan.builders`, `/v1/models`, no port, no query, no fragment, no
  userinfo — so a look-alike host, another route on the same host, or a different
  port is refused like any other remote host. The guard runs before a socket is
  opened, and the only escape, `NAN_MODEL_SYNC_ALLOW_URL`, names one exact URL for
  the deterministic tests: no script here sets it, the installed job does not set
  it, and it can never turn into "any remote host is fine"
- no usable credential: `NAN_API_KEY` is not set and the keychain item `NAN_KEY`
  holds no key, or `security(1)` is not on `PATH`, or the key carries a control
  character and so cannot be a header value. The refusal names
  `task -g nan:check`, which verifies the item and prints its length, never the
  key

Whenever the helper refuses, the script says so plainly:

```text
sync-models: /Users/you/.gentle-shell/agent/models.json was not modified
```

| Variable | Default |
| --- | --- |
| `NAN_PI_MODELS_PATH` | `~/.gentle-shell/agent/models.json` (same as the installer) |
| `NAN_MODEL_SYNC_URL` | `https://api.nan.builders/v1/models` (the known NaN models endpoint) |
| `NAN_MODEL_SYNC_TIMEOUT` | `10` seconds per request |
| `NAN_SYNC_INSTALL_TIMEOUT` | `20` seconds; the installer's bound on the one refresh it runs right after `--wire-pi` wires the base URL |
| `NAN_MODEL_SYNC_ALLOW_URL` | unset; one exact URL the guard accepts in addition to a loopback host and the known endpoint. A test-only escape: no script here sets it and neither does the installed job |
| `NAN_API_KEY` | unset; the key on the command's environment, which wins over the keychain |

### The credential

Two sources, in this order, and nothing else:

1. `NAN_API_KEY`, when it is set in the environment and holds a non-empty value.
2. Otherwise the macOS keychain: `security find-generic-password -s NAN_KEY -w`.
   This is the same item the global `Taskfile.yml` uses (`task -g nan:key`,
   `nan:check`, `nan:token`, `nan:bruno`) and the same one the Bruno collection's
   pre-request script reads.

With neither source holding a key the helper refuses, names
`task -g nan:check`, and writes nothing. `providers.nan.apiKey` in `models.json`
is **never** a credential source: it is a field this sync preserves untouched as
part of the user's curation, and a `!command`-style lookup there is neither read
nor executed. Storing a key in `models.json` is out of scope by design.

The key is read in-process, sent as the `Authorization` header to the known NaN
models endpoint and nothing else: it is never printed, logged, written to a
backup or a model list, put in the plist, or passed in any argv. The only process
the helper spawns is that fixed keychain lookup, whose argument list is
exactly `find-generic-password -s NAN_KEY -w`.

### When the model list refreshes

One writer, one command, four moments:

| When | What runs it |
| --- | --- |
| at install | `--wire-pi` runs the installed `~/.local/bin/nan-model-sync/sync-models.sh` once, after the base URL is wired and before the agent is loaded, so the catalog is right the moment the provider points at the relay |
| at every launchd load of the agent | `RunAtLoad` in `com.javitxy.nan-model-sync.plist`: a login or a `launchctl bootstrap` refreshes the catalog |
| daily at 04:17 local | `StartCalendarInterval` in the same plist (machine time zone) |
| on demand, in an already-running session | `bash ~/.local/bin/nan-model-sync/sync-models.sh`, or `bash scripts/sync-models.sh` from this checkout; `--dry-run` prints the plan instead |

**There is no per-app-open hook, and this repository cannot add one.** Gentle
Shell (Pi) exposes no startup hook this install can register, and its profile
configuration is edited through the app's own UI, which an installer must not
touch. A session that is already open therefore keeps the catalog it loaded
until the next launchd load, the next 04:17 run, or the manual command. That is
the whole reason the list is made correct at install time: a fresh install needs
no second action, and the gaps left are load and 04:17.

The installer writes the agent when, and only when, it is run with `--wire-pi`:
label `com.javitxy.nan-model-sync`, installed copy at
`~/.local/bin/nan-model-sync/sync-models.sh` with its helper beside it, carrying
both `RunAtLoad` and a `StartCalendarInterval` of `Hour` 4 and `Minute` 17. It is
the same manual command on a schedule, reading the same known NaN models
endpoint directly: the plist carries no environment and no argument beyond
`--models`, so the launcher's own default URL applies and the key it uses at run
time can only come from `NAN_API_KEY` or the keychain item `NAN_KEY`, exactly as
the manual command does. A plist at that path that runs another program is
refused and left byte-identical, and one this installer already owns is never
overwritten: remove it to change the schedule. An agent installed before
`RunAtLoad` existed keeps its bytes for that same reason, so remove it and re-run
the installer to gain the at-load refresh. `--uninstall --unwire-pi` removes the
job and the installed copy; a plain install writes no agent and a plain uninstall
leaves it alone.

The refresh at install is bounded and never fatal. The installer allows it
`NAN_SYNC_INSTALL_TIMEOUT` seconds (20 by default). When the key cannot be
resolved, the endpoint is unavailable, or the bound expires, the installer stops
the refresh, says so on stderr, names `bash <installed script> --dry-run` and
`task -g nan:check`, and **keeps the `baseUrl` wiring**: a model list that cannot
be read this minute is not a reason to leave the provider unwired, and the
agent's next run picks the refresh up. The bound stops the installed launcher; a
helper already inside its single request finishes at its own
`NAN_MODEL_SYNC_TIMEOUT` and writes atomically, so nothing is half written. It
runs before the agent is loaded, which keeps one writer on `models.json` at a
time. `--dry-run` prints that step as a plan line and runs nothing, and an
install without `--wire-pi` runs no refresh at all and leaves `models.json`
untouched.

The manual command, the agent and the install-time run share that one code path,
so none of them adds a second writer. `bash scripts/sync-models.sh --dry-run`
reports exactly what the next scheduled run would change.

## Tests

```bash
go vet ./... && go test ./...
bash scripts/tests/pi-wire.sh
bash scripts/tests/limits-wiring.sh
bash scripts/tests/model-sync.sh
```

Tests never dial the real provider: every upstream is an `httptest` server, and
no test binds outside loopback. Budget state is kept in each test's own
`t.TempDir()`, so no test can spend an operator's real month. The shell suites
keep every path they touch under one `mktemp -d` directory, point `HOME` into it,
and reach no real `models.json`, no `~/.local/bin` and no live launchd job; the
model-sync suite's only server is a loopback stub the kernel binds to a free
port, and its credential assertions use a fake key with a stubbed `security`, so
no real keychain is read and the key is proved absent from stdout, stderr, argv,
the plist and every file the run writes. The suite's default-URL and URL-guard
cases are asserted in-process or through a staged copy of the launcher, so the
vendor endpoint is never dialled even though it is now the default destination.
The installer's own post-wire refresh is never a vendor call in the suite either:
the staged launcher is either pointed at a closed loopback port, so it refuses in
a fraction of a second, or replaced by a stub that records its invocation and
fails or sleeps on demand.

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
`unstated` for any dimension the manifest left empty, states the image budget
with the state file it uses, and states the retry count and the two timeouts
(`unset` when they keep today's unbounded behaviour). When `--limits` is passed,
one more line states the override file and the numbers that came out of the
merge. Two refusals are deliberate: no `--gates` (the limits
come from the manifest, never a default) and a gate with `enforced: false` (intent
without a proxy is not a limit). A third is the override file itself: a value it
states that a rendered gate would refuse stops the process.

`start.sh` is not a boot service: it runs the relay in the foreground, and
after a machine restart the relay is down until an operator starts it again —
so flip a gate to `enforced: true` only when that is the arrangement you want.
To stop a foreground relay, signal the `exec`ed process: `kill <pid>`. When the
relay should survive restarts under launchd, use the installer below.

Limits live in the artifact, not here: changing a number means editing the
manifest, re-rendering, and restarting the relay. The exceptions are stated and
narrow: the image budget, because no artifact states it, comes from the two
environment variables above; and one local `--limits` file may override the
gate's numbers field by field when the platform has not rendered the numbers the
relay must enforce. A numbers change in that file (or in the gates artifact when
no override is passed) can be applied to a running relay with `kill -HUP <pid>`
instead of a restart: the relay validates the source again, refuses an invalid
one without exiting, and applies a valid one without dropping the listener or
in-flight requests. The counters the budget writes are the only state this
process keeps between restarts.

## Install into Gentle Shell

On macOS, one command installs the relay as a launchd job that Gentle Shell
(Pi-based) can point at:

```bash
bash scripts/install-gentle-shell.sh <gates.json>
```

Render `gates.json` first, in `jai_full_agent`:

```bash
node scripts/render-gates.mjs --manifest platform/agents/ai-suite-orchestrator.json --out <gates.json>
```

What it writes:

| Path | What |
| --- | --- |
| `~/.local/bin/nan-proxy` | the built binary (override: `NAN_INSTALL_PREFIX`) |
| `~/ai_suite/configs/nan/gates.json` | the copy of the artifact the job runs against (override: `NAN_GATES_PATH`) |
| `~/ai_suite/configs/nan/limits.json` | only with `--limits <file>`: the override the job runs against (override: `NAN_LIMITS_PATH`; removed on uninstall) |
| `~/Library/LaunchAgents/com.javitxy.nan-proxy.plist` | the launchd job, label `com.javitxy.nan-proxy`, listening on `127.0.0.1:8083` |
| `~/Library/Logs/nan-proxy.log` | the job's stdout and stderr |
| `~/.local/bin/nan-model-sync/sync-models.sh` | only with `--wire-pi`: the installed copy of the model refresh, with `sync_models.py` beside it (override: `NAN_SYNC_DIR`) |
| `~/Library/LaunchAgents/com.javitxy.nan-model-sync.plist` | only with `--wire-pi`: the model-list refresh, label `com.javitxy.nan-model-sync`, run at every launchd load (`RunAtLoad`) and daily at 04:17 local (`StartCalendarInterval`) |
| `~/Library/Logs/nan-model-sync.log` | the refresh job's stdout and stderr |

Resilience knobs set in the environment at install time (`NAN_PROXY_RETRIES`,
`NAN_PROXY_RESPONSE_HEADER_TIMEOUT`, `NAN_PROXY_REQUEST_TIMEOUT`,
`NAN_PROXY_BUDGET_STATE`, `NAN_PROXY_USAGE_LOG`) are baked into the job; unset
ones keep the proxy's own defaults. `--dry-run` prints the plan without writing;
`--listen` changes the address.

Check health and metrics:

```bash
curl -s http://127.0.0.1:8083/healthz
curl -s http://127.0.0.1:8083/metrics
```

After editing the installed limits copy, reload the running job in place with
`kill -HUP <pid>` (or `launchctl kill HUP gui/$(id -u)/com.javitxy.nan-proxy`)
instead of a `bootout` + `bootstrap`: the relay re-validates the file, logs what
changed, and keeps serving throughout; a malformed edit is refused and the
previous limits stay in force.

Wire Gentle Shell / Pi: the nan provider's base URL is
`http://127.0.0.1:8083/v1`; the credential stays the caller's own
`Authorization` header — the relay never stores a key. Limits come only from
the gates artifact. With `--wire-pi` the catalog is also refreshed once during
the install, so nothing has to be done by hand in a second step; a session that
was already open is refreshed with `bash ~/.local/bin/nan-model-sync/sync-models.sh
--dry-run` and then without `--dry-run`, because no per-app-open hook exists (see
[When the model list refreshes](#when-the-model-list-refreshes)).

Rotate the artifact: re-render it, then run the installer again with the new
file — it replaces the copy and restarts the job.

Uninstall:

```bash
bash scripts/install-gentle-shell.sh --uninstall
```

It stops the job and removes the plist, the binary and the limits copy the
installed job names; the budget state file is left alone. A `limits.json` the
job does not name is left alone too. Add `--wire-pi` to the install command to
point `providers.nan` at the relay and install the daily model refresh, and
`--unwire-pi` here to restore the previous `baseUrl`; see the Gentle Shell
section above. `--uninstall --unwire-pi` also removes the daily refresh agent and
its installed copy, while a plain `--uninstall` leaves them in place; an agent
whose plist runs another program is refused, never adopted.
