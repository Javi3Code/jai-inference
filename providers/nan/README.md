# nan-proxy

A local relay that puts measured limits in front of the nan provider. It reads a
`jai-full-agent.gates/v1` artifact, enforces the numbers the artifact declares on
the OpenAI-compatible surface the provider exposes, and answers a saturated
request with an OpenAI-shaped `429` instead of forwarding it. The artifact is
produced by the platform's own render step and this repository never edits it.
The relay is not a credential store (the caller's own `Authorization` header is
the only one the provider ever sees), not a source of numbers, and not a tunnel:
it proxies the routes below and answers `404` for the rest.

```bash
go build -o bin/nan-proxy ./cmd/nan-proxy        # bin/ is gitignored
./bin/nan-proxy --gates <gates.json> --listen 127.0.0.1:8083
curl -s 127.0.0.1:8083/healthz
curl -s 127.0.0.1:8083/metrics
```

## Contents

- [Limits in force: the artifact, and one optional override](#limits-in-force-the-artifact-and-one-optional-override)
- [Routes](#routes)
- [Per-model concurrency](#per-model-concurrency)
- [Rate limiting, retries, timeouts](#rate-limiting-retries-timeouts)
- [Errors answer in the OpenAI shape, typed by status](#errors-answer-in-the-openai-shape-typed-by-status)
- [Images have a budget, and it is the only number this process owns](#images-have-a-budget-and-it-is-the-only-number-this-process-owns)
- [The usage log](#the-usage-log)
- [Failure log lines](#failure-log-lines)
- [Sweep and capture limits](#sweep-and-capture-limits)
- [Metrics](#metrics)
- [Loop guard](#loop-guard)
- [Capabilities](#capabilities)
- [Running it in a sandbox](#running-it-in-a-sandbox)
- [The listen guard: loopback unless the operator opts in](#the-listen-guard-loopback-unless-the-operator-opts-in)
- [Operations](#operations)
- [Install into Gentle Shell](#install-into-gentle-shell)
- [Refresh the Pi model list](#refresh-the-pi-model-list)
- [Tests](#tests)
- [License](#license)

## Limits in force: the artifact, and one optional override

The artifact's `limits` object is the only source of numbers: `maxConcurrent`
(how many requests may be in flight at once), `requestsPerMinute` (the per-caller
budget: at most that many admissions in any rolling 60-second window),
`slotTtlSecs` (the hard ceiling on a held slot), `queueWaitMs` and `maxQueued`
(the bounded slot wait — how long a request may wait for a full bound and how
many requests may wait at once; the only dimensions with relay-side stated
defaults, below),
`maxConcurrentPerModel` (an optional uniform per-model subdivision of
`maxConcurrent`: one whole number >= 1 applying to every model name a request
names, each with its own dynamically created bucket — never extra capacity on top
of the whole, and never a map; below). An empty `limits` object means that
dimension is not metered: this process never substitutes a default for a
measured number, and it refuses to start when no gate is in force (a gate with
`enforced: false` counts as intent without a proxy, also refused). The one
number it owns is the image budget, which defaults deliberately low (below).

While the platform still renders `"limits": {}`, one local override may stand in
for it: `--limits <file>` names a JSON file carrying exactly the object a gate's
`limits` field carries, so the numbers in [docs/gates-settings.md](docs/gates-settings.md)
can be copied without translation:

```json
{ "maxConcurrent": 7, "requestsPerMinute": 60, "slotTtlSecs": 600,
  "queueWaitMs": 30000, "maxQueued": 32, "maxConcurrentPerModel": 4 }
```

- **Absent, nothing changes**; a stated field wins, an omitted field keeps what
  the gate declared. Omitting `maxConcurrentPerModel` leaves every model bounded
  by the global queue alone; stating one integer replaces the gate's cap.
- **Validated before binding, by the gate's own rules**: every stated number at
  least 1, `maxConcurrentPerModel` may only subdivide a stated `maxConcurrent`
  without exceeding it, the removed shapes `maxConcurrentUnlisted` and a
  `maxConcurrentPerModel` object are refused by name with the new shape, and
  unknown fields are rejected.
- **Reloadable on SIGHUP**: `kill -HUP <pid>` re-reads the limits source the
  relay was started with. An invalid file is refused and the running limits stay
  in force; a valid change applies without dropping the listener or in-flight
  requests. Bucket counts are kept whether or not a cap is in force, so stating
  a cap enforces it against requests already in flight, and reducing a cap below
  the in-flight count honours those requests
  and refuses new admissions on the new bound. The startup guard runs on reload
  too: with no `--limits` override, a reloaded gate whose limits are now empty
  is refused by name (`gates.UnmeteredRefusal`) and the limits in force stay
  untouched — emptying the artifact's limits and reloading can never swap in
  unlimited concurrency.

Both launch paths carry the override: `scripts/start.sh` accepts `--limits
<file>` or `NAN_PROXY_LIMITS` (the flag wins); the installer accepts `--limits
<file>` and copies it beside the gates artifact. The override never edits the
artifact, never replaces the gate, and never carries a credential or an address.

The startup guard refuses the empty-artifact case the override exists for: a
rate-limit gate (`kind` `rate-limit` or `concurrency`) with an empty `limits`
object and no `--limits` override stops the process with a named error — the
relay would otherwise serve unlimited concurrency (`slotsMax` 0 admits every
request). The guard is additive: a gate that is not a rate-limit kind starts as
before, and an explicit valid override always wins. The guard is the named rule
`gates.UnmeteredRefusal`, and two shapes it must not confuse: a gate explicitly
disabled (`enforced: false`) is refused as "declared but not enforcing", never
as empty limits — the guard never fires on it; and an explicit
`maxConcurrent: 0` (or any stated value below 1) is refused by name as
set-but-invalid — a stated concurrency limit must be >= 1 — never as empty
limits, because an explicit 0 is a statement, not an absence. The same guard
runs on every SIGHUP reload (with no `--limits` override), so emptying a gate's
limits in the artifact and reloading is refused by name and keeps the limits in
force rather than applying unlimited concurrency.

## Routes

| Route | Served |
| --- | --- |
| `/v1/models`, `/v1/chat/completions`, `/v1/embeddings`, `/v1/responses`, `/v1/usage` | gated like every other route; `/v1/usage` carries its own 30 rpm budget upstream |
| `/v1/rerank`, `/v2/rerank` | the rerank surface; the official API serves the same endpoint on both |
| `/v1/decisions` | the decisions surface (below); gated like every other route |
| `/v1/images/generations`, `/v1/images/edits` | served with the image budget guard in front |
| `GET /v1/models/{id}` | deliberately not served: the provider's API exposes no single-model retrieval |
| anything else | `404` with code `unknown_path` |

The request body is forwarded byte for byte and the response streams as it
arrives; nothing is read from the environment for the upstream and no key is
written.

### The decisions surface

`POST /v1/decisions` is the provider's native text-decisions endpoint
([documented: https://nan.builders/es/docs/api#tag/decisions]): the caller
posts a model, an input (a string or text messages) and 1..64 typed questions,
and the upstream answers with the JSON answers in order plus a usage object.
The relay serves it like every other route — the body is forwarded byte for
byte, the answer passes through untouched, and the caller selects the model
(`qwen4-35b-a3b-decide` today); the relay never rewrites a model or a
parameter (ADR 0003). Question validation (the 1..64 bound, the question
shape) is the upstream's: the relay parses nothing but the model name for its
own bucket selection.

The official request shape — one `predicate` question, from the provider's
API reference:

```bash
curl -s http://127.0.0.1:8083/v1/decisions \
  -H "Authorization: Bearer $NAN_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"model":"qwen4-35b-a3b-decide","input":"Alert: checkout requests are timing out with HTTP 503.","questions":[{"type":"predicate","instructions":"Does this incident require paging the on-call engineer right now?"}]}'
```

`model` is optional — when omitted the upstream defaults it to
`qwen4-35b-a3b-decide`; the relay never selects or substitutes a model
(ADR 0003). `input` is a string or a text-message list; each question is
`choice`, `predicate` or `score`. The upstream answers the typed answers in
question order plus a usage object whose `output_tokens` is always `0` — the
engine runs one zero-output calibrated readout pass per question, so output
bills 0 credits; input still bills (uncached prompt tokens at 12 credits per
1M, shared-cache tokens at 1.2 per 1M).

The usage record reads the decisions usage shape into the same keys every
other surface uses: `input_tokens` lands as `prompt_tokens`, `output_tokens`
lands as `completion_tokens` — and the decisions API states `output_tokens` 0
by contract, so a zero is recorded as `0`, never read as absence — and
`input_tokens_details.cached_tokens` lands as `cached_tokens`, still a subset
of the input count. The decisions shape is read on that route only, through
the capture the relay builds for it: a `/v1/usage` metering row or a
`/v1/responses` answer carrying an `input_tokens` or `output_tokens` field is
never accounted as a generation count, and every other surface keeps reading
exactly the keys it read before.

The relay carries no method policy on the route, exactly as on every other:
the caller's method travels as-is, and POST-only is the upstream's own
contract to answer — a non-POST answer is forwarded and classified like any
other upstream answer.

The upstream bounds a decisions request body at 4 MiB and allows 5 in-flight
requests per member; those are upstream facts the relay does not restate. The
local bounds stay the artifact's: the uniform per-model cap in force today is
4, below the upstream's 5, and no quota is hardcoded in the relay — changing
either number is a limits edit, never a code change.

## Per-model concurrency

`maxConcurrentPerModel` is a **uniform cap on every model name**, never a
reservation and never extra capacity on top of the whole: one whole number >= 1
stated in the limits, applying to every model a request names. It is one integer,
not a map — the limits carry no model knowledge. Every request holds one token of
the global queue (`maxConcurrent`), so the total in flight never exceeds it; a
request naming a model **also** holds one token of that model's own bucket, which
the relay creates dynamically the first time it sees the model.

### Every model gets a bucket; none is privileged

There is no curated list and no "unlisted" concept: a request for any model name
holds the global queue token **and** spends that model's bucket, capped at
`maxConcurrentPerModel`. The cap is per normalized model name, so a burst of one
model can never occupy global capacity another model needs; the global queue stays
the hard total and refuses first when it is full. A request whose body names no
readable model holds a queue token alone, bounded by the global cap only — and
so does a model name that normalizes to empty (a bare `nan/` prefix, a bare
marker): it is never counted in a bucket, so it never meets a per-model bound
and can never leak one. With no
`maxConcurrentPerModel` stated, every model is bounded by the global queue alone —
there is no per-model cap at all. The usage log records
`concurrency:<normalized-model>` when a model's bucket is full.

### Model matching: normalization picks the bucket

The model is read from a bounded 16 KiB peek of the request body. The bucket a
request spends is chosen by the documented normalization applied to the request's
model name, so aliases of a model share one bucket:

| Rule | Example |
| --- | --- |
| case-insensitive | `DeepSeek-V4-Flash` → `deepseek-v4-flash` |
| provider prefix stripped | `nan/deepseek-v4-pro` → `deepseek-v4-pro` |
| draft markers stripped | `glm5.3-flash-draft` → `glm5.3-flash` |
| date-like `-YYYYMMDD` stripped | `deepseek-v4-pro-20250605` → `deepseek-v4-pro` |
| `-v<digits>` version marker stripped | `deepseek-v4-flash-v2` → `deepseek-v4-flash` |

Normalization never guesses model identities: a trailing segment that is not a
known marker stays (`glm5.3-flash-2` stays itself).

**DeepSeek example.** With `{"maxConcurrent": 7, "maxConcurrentPerModel": 2}`, a
request naming `DeepSeek-V4-Flash-20250605` normalizes to `deepseek-v4-flash` and
spends that bucket, capped at 2; a request naming `deepseek-v4-pro` spends its own
bucket, also capped at 2 — never the whole 7.

A refusal names the bound that refused; a spent bound is waited on first, not
answered at once by default. The one bounded admission queue serves both
concurrency and rate: a request that finds its model's bucket, the global queue,
or its caller's `requestsPerMinute` window full waits up to `queueWaitMs`
(default `30000`, `0` keeps instant refusal) and at most `maxQueued` requests may
wait at once (default `32`, `0` means no queueing — a request arriving when the
queue is full is refused at once). Nothing is consumed while a request waits;
a rate admission and a concurrency slot are taken together only when both are
satisfiable, and a rate-blocked waiter is woken when its window frees a slot. A
negative value in either field is an invalid config, refused at startup and at
reload like every other stated number.

A refusal keeps the same `429` shape (`rate_limit_exceeded` on the rate bound,
`concurrency_limit` on a concurrency bound) and a `Retry-After` header: whole
seconds, at least 1, carrying the honest wait until the oldest admission leaves
the rolling window on a rate refusal (omitted if the window has already freed a
slot by the time a wait expires) and the slot-wait window on a concurrency
refusal. Only a request that actually spent a rate admission refunds it when
cancelled or refused; a waiter that never consumed one refunds nothing.
`nan_proxy_queued_total` counts rate waiters too, `nan_proxy_rejected_rate_total`
moves only on real rate refusals, and `queue_wait_ms` records the wait on
admission or wait-expiry refusal. The usage log records `rate_limit` on a rate
refusal and
`concurrency:<normalized-model>` or `concurrency` on a concurrency refusal. The relay refuses to
start when a stated `maxConcurrentPerModel` is below 1, when it is stated without
`maxConcurrent`, when it exceeds `maxConcurrent`, or when the removed shapes
`maxConcurrentUnlisted` or a `maxConcurrentPerModel` object are stated.

## Rate limiting, retries, timeouts

The provider meters requests per minute per API key, so the relay's per-minute
window is keyed on the caller's `Authorization` header: a short SHA-256
fingerprint (16 hex chars), not reversible to the credential. The gate is exact:
at most `requestsPerMinute` admissions in any rolling 60-second window per
caller, and a refund removes the most recent admission. The usage log records
the key under the neutral `caller` field (`cred:<fingerprint>`, or
`ip:<address>` when no credential travelled), and a refused request refunds the
caller's rate admission.

**Where the 60 RPM does and does not apply.** The upstream bound is 60 requests
per minute and 7 simultaneous requests *per API key* (observed on this host);
setting `requestsPerMinute: 60` in the local `limits.json` lets the relay park
the overflow in its bounded queue instead of the upstream answering 429. For the
concurrency bound, set `maxConcurrent: 6` rather than 7: a local bound equal to
the upstream's 7 leaves zero headroom, and upstream concurrency 429s dominate the
observed traffic (93 on 2026-12-23, 149 on 2026-12-24, against a median of only
31–35 requests in the preceding 60 s). `limits.json` lives outside this repo, so
this is a documented recommendation, not a setting the repo carries. That 60 RPM
is **not a global ceiling**: each distinct `Authorization` value gets its own
window (`cred:<fingerprint>`), so different credentials do not share the budget,
and a request without a header falls back to the `ip:<address>` window. It also
does not run at all on an unstated dimension (an empty `limits` object means
unmetered — the relay never substitutes a measured number), on paths the relay
does not proxy (anything outside `Paths`, answered 404 before the gates), or on
`/healthz` and `/metrics` which are not proxied inference requests. Concurrency
and rate are checked together on the one admission queue, so a request waits
only for the bounds it needs and never consumes a slot or a rate admission while
waiting.

Retries are **gated on idempotency**: a retryable transient failure is
retried only when the inbound request carries a syntactically valid
`Idempotency-Key` header — present, non-empty, at most 255 bytes, every byte
visible ASCII (`0x21..0x7E`: no CR/LF, no control characters, no space). The
header travels upstream unchanged (the relay copies the caller's own headers
and never consumes, renames or rewrites it — ADR 0003); the relay verifies
the header's presence and format only, never the upstream's idempotency
semantics — the caller supplies the guarantee. A missing or invalid key means
a single attempt even on a normally retryable failure, answered with the
relay's own classified error (the message names the gate), never the raw
upstream body. The budget is **disabled by default**: an unconfigured relay makes
a single attempt — enabling retries is an explicit operational decision, because
a blind retry of a request the provider may have partially executed can duplicate
its generation on a metered provider. Enabling requires both `NAN_PROXY_RETRIES=<n>`
with `n>0` and the idempotency gate above — the gate is unchanged and remains
the only path to retries when enabled. `0` (the default) disables the retry
path and restores the one-attempt behaviour.
The retry set is `429`
and the `5xx` range **except 501 and 505** — the two 5xx that name a permanent
defect (the server does not implement the request, or does not speak its HTTP
version) — and never any other `4xx`, which keep propagating verbatim. An
upstream `Retry-After` header (seconds or HTTP-date) is honoured, capped at 30
seconds — fixed in code, not configurable; when the header is absent or
unreadable, the relay waits a capped exponential backoff (250 ms base, 2 s cap)
with full jitter. Only a request whose body the relay still holds is retried
(with retries on, the body is buffered up to 1 MiB so every attempt gets a
fresh reader; a body beyond the bound is forwarded byte for byte but never
retried — and a retryable answer to it still ends with the relay's own
classified error, named as a single attempt, never the raw upstream body, pinned
by `TestUnbufferableRetryableAnswerEndsClassifiedInOneAttempt`). Each attempt **releases its concurrency slot before the wait and
re-acquires it under the gates** before the next attempt — the retry re-enters
the bounded queue instead of bypassing it, and a retry that finds the bound
full ends with the relay's own classified error. A stream that has already
committed bytes to the client is never retried; the interrupted-stream
behaviour stands. **One retry budget per client request, never per hop.** When
the budget is spent the relay answers with **its own classified error, never
the raw upstream body**: a 429 cause is answered `429` with code
`upstream_rate_limit`, any other retryable cause `502` with code
`upstream_error`, and the message names the upstream status and the attempt
count. With the retry path disabled (`NAN_PROXY_RETRIES=0`), upstream error
answers are still passed through untouched. A retryable answer to a request
without a valid `Idempotency-Key` is answered with the relay's own classified
error naming the gate — the same shape as a spent budget, never the raw
upstream body.

A **transport failure** — the call died before the upstream answered
(connection refused, reset, a dead connection) — is retried inside the same
budget exactly like a retryable status: same slot release/re-acquire, same
capped backoff, `retries` counted on the record. The one exception is the
relay's own response-header deadline, which stays **single-attempt**: another
attempt would triple the caller's wait on an upstream that only needs time.
When the transport budget is spent the relay answers its own `502` with code
`upstream_unavailable` naming the attempt count — `the upstream provider did
not answer after N attempts` — and with `NAN_PROXY_RETRIES=0` the single-
attempt message `the upstream provider did not answer` is unchanged. A
retried-and-succeeded request carries `retries` > 0 and no `upstream_error`;
an exhausted one carries `upstream_error` true and the classified cause in
`upstream_failure` (`timeout`, `connect`, `reset`, `eof`, `other` — the
response-header deadline reads as `timeout`).

Both timeouts are opt-in and a set-but-unreadable value stops the process.
`NAN_PROXY_RESPONSE_HEADER_TIMEOUT` (unset → the stated default of 60 s,
`relay.DefaultResponseHeaderTimeout`,
`providers/nan/internal/relay/relay.go:181`) bounds the time from sending a
request to receiving response headers, so an upstream that accepts and never
answers releases its slot within a bounded wait; the bound covers the headers
only — a stream that starts headers promptly runs to its end however long it
takes — and the env var overrides the default. `NAN_PROXY_REQUEST_TIMEOUT`
(unset) is the overall deadline for one forwarded request, applied through its
context, and stays unbounded when unset. `NAN_PROXY_STREAM_IDLE_TIMEOUT`
(unset → the stated default of 300 s, `relay.DefaultStreamIdleTimeout`)
bounds a negotiated SSE stream that produces no byte: a stalled stream is
aborted, classified exactly like a truncated stream (`stream_interrupted`),
and releases its slot within the bounded wait; `0` (or `off`/`false`/`no`,
case-insensitive) disables it, and a set-but-invalid or negative value stops
the process naming the variable. Raise `NAN_PROXY_RESPONSE_HEADER_TIMEOUT`
when an upstream answers long **non-streaming** completions past the default
60 s: a non-streaming answer computes its whole completion before its headers
arrive, so the header wait bounds the generation's think time — a streaming
answer that starts headers promptly is never cut off by it. The relay's own
transport forces HTTP/2; a caller-supplied `Transport` is used as given and
owns its own protocol.

## Errors answer in the OpenAI shape, typed by status

Relay-generated errors keep the `code` that names the exact limit or failure
(`rate_limit_exceeded`, `concurrency_limit`, `image_budget_exhausted`,
`credit_budget_exhausted`, `budget_state_unavailable`, `unknown_path`,
`upstream_error`, `upstream_rate_limit`), and the
`type` follows the status: `429` is `rate_limit_error`, any other `4xx` is
`invalid_request_error`, and `5xx` is `server_error`. Rate and concurrency
refusals carry a `Retry-After` header: the honest wait until the oldest admission
leaves the rolling window (omitted if the window has already freed a slot by the
time a wait expires), or the slot-wait window still ahead of the caller (whole
seconds, at least 1) for a concurrency refusal — instant, queue-full or expired
wait alike. An exhausted
retry budget — or a request the idempotency gate kept single-attempt — is
answered with the relay's own classified error (`upstream_error`
on `502`, `upstream_rate_limit` on `429`) naming the upstream status and the
attempt count, never the raw upstream body; a transport failure that never got
an upstream answer keeps the `upstream_unavailable` code and names the attempt
count once the retry path fired. Non-retryable upstream answers
(client errors, `501`/`505`, and everything the retry path is off for) are
passed through untouched. When an upstream read fails **after** the status
headers were already sent — or a negotiated SSE stream on the chat completions
path ends cleanly without its terminal completion signal (`data: [DONE]` or a
non-null `finish_reason`) — the caller still receives the truncated stream, the
usage record carries `stream_interrupted: true` and `upstream_error: true`, and
`/metrics` exposes `nan_proxy_stream_interrupted_total`. Hop-by-hop headers are
filtered when upstream response headers are copied to the caller.

## Images have a budget, and it is the only number this process owns

Two image routes are proxied — `POST /v1/images/generations` (JSON) and
`POST /v1/images/edits` (`multipart/form-data`) — and forwarded faithfully. The
provider does not say what an image costs, so the relay keeps its own ceiling on
disk and refuses before the provider is reached:
`NAN_PROXY_IMAGES_PER_MONTH` (default `25`, images per calendar month, UTC) and
`NAN_PROXY_CREDITS_PER_DAY` (default `10`, credits per calendar day, UTC, where
each image is debited as one credit). Both must be positive integers; a
set-but-unreadable value stops the process. The count debited is the `n` the
request declares, read from the first 64 KiB of the body; a body that declares no
`n`, or keeps it beyond that window, is metered as **one** image. The guard
meters what the caller *declares*, not what the provider bills.

An exhausted budget is evaluated **before** the provider is contacted, consumes
nothing, and answers `429` with code `image_budget_exhausted` or
`credit_budget_exhausted` and a `message` naming the numbers behind it. The
refusal is recorded in the usage log (`rejected: image_budget` or
`credit_budget`) and `/metrics` exposes `nan_proxy_rejected_budget_total`. No
`Retry-After` is sent. If the state file cannot be written at all, the request is
refused with `503` and code `budget_state_unavailable`. When the budget runs out
mid-month nothing else breaks: images are refused until the calendar month
turns, which happens without intervention. To raise a limit, change the
environment variable and restart the relay; to genuinely reset a month, delete
the state file deliberately.

The state file lives at `$XDG_STATE_HOME/nan-proxy/budget.json`, or
`~/.local/state/nan-proxy/budget.json` when `XDG_STATE_HOME` is unset (override:
`NAN_PROXY_BUDGET_STATE`). One file holds both windows, e.g.
`{"month":"2026-12","images":3,"day":"2026-12-07","credits":3}`. Every write is
a temp file + sync + rename. A state file that exists but cannot be parsed is a
**startup error**.

## The usage log

`NAN_PROXY_USAGE_LOG` names a JSONL file, one record per proxied request
(`ts`, `path`, `request_id`, `status`, `duration_ms`, `queue_wait_ms`, `model`,
`prompt_tokens`, `completion_tokens`, `cached_tokens`, `reasoning_tokens`,
`images`, `caller`, `rejected`, `usage_seen`, `upstream_error`, `retries`,
`stream_interrupted`, `upstream_failure`, `response_invalid_utf8`). `request_id` is on every record: an inbound
`X-Request-Id` of 1..128 `[A-Za-z0-9._-]` characters is reused as received,
otherwise 16 lowercase hex characters are generated from `crypto/rand` — and a
generated id never travels upstream. Every response the relay answers also
carries an `X-Request-Id` header with that same value (a forwarded answer sets
it on top of the copied upstream headers; relay-authored errors carry it too).
`queue_wait_ms` is a positive integer and appears only when the request waited
in the admission queue (queued admission or wait-expiry refusal); a request
that never waited omits it. `model` appears on refusal records too when the
admission path read one from the request body, and stays absent when no body
model was read. `upstream_error` marks every record whose response status came from the
upstream and is >= 400 — any forwarded error status (520, 503, 500, an upstream
429, 501, a 4xx) is classifiable without guesswork — alongside the dead-upstream
transport, spent retry budget and interrupted stream records. Local refusals
never carry it: they never reach the upstream and have their own `rejected`
field; 2xx records stay unmarked. `upstream_failure` classifies a dead-upstream
record's transport cause — `timeout` (the relay's own response-header deadline
reads as timeout), `connect`, `reset`, `eof`, `other` — and appears only on the
records the relay answers with its own `502` because the upstream never
answered; a forwarded error status is already classifiable through
`upstream_error` and carries no cause key. `response_invalid_utf8` is present
as `true` only when the forwarded response body carried invalid UTF-8: the
relay checks the body's UTF-8 well-formedness as it streams, carrying at most
the partial rune tail across reads — a valid multi-byte character split across
reads never counts, the body is never buffered, delayed or rewritten, and a
valid response never carries the key. `NAN_PROXY_USAGE_LOG_MAX_BYTES` bounds it
(default 64 MiB): past the bound the file rotates to `<path>.1`. A rotation
that cannot complete never silences the log — the file stays open and keeps
receiving records — and a record the log cannot append is never dropped
silently: both facts are counted (`nan_proxy_usage_rotation_failures_total`,
`nan_proxy_usage_write_failures_total`) and warned through the failure log
lines below. A value that is set but not a positive integer
stops the process with a message naming the variable — a typo never quietly
becomes the package default. Unset records nothing, and
`NAN_PROXY_USAGE_LOG=off` (also `0`, `false`, `no`; case-insensitive,
surrounding whitespace ignored) is the documented off switch: the value records
nothing and creates no file, so an operator can turn the log off explicitly —
the installer default stays on for everyone who does not set it. Any other
value is the log's path, exactly as before. `cached_tokens` is the
upstream's own cached-token count, a **subset** of `prompt_tokens`, never an
addition to it, and absent — never zero — when the answer did not report it.
`reasoning_tokens` is the upstream's reasoning-token count
(`completion_tokens_details.reasoning_tokens`), a **subset** of
`completion_tokens`, and absent — never zero — when the answer did not report
it; nan's upstream may not emit it, so its absence is the normal case. A
decisions answer (`/v1/decisions`) reports the same keys under different
upstream names — `input_tokens`, `output_tokens` (0 by contract, recorded as
0), `input_tokens_details.cached_tokens` — and the capture reads them into
exactly these fields on that route only, so one consumer reads every surface
without any other surface's accounting ever seeing the decisions keys.
Nothing is cached by this proxy.

## Failure log lines

The relay warns on the failures it makes visible — never on a clean end — one
structured `key=value` line per failure, correlated with the request:

```
nan-proxy: upstream failure request_id=<id> model=<model> caller=<caller> path=<path> status=<status> cause=<cause> attempts=<n> duration_ms=<ms>
nan-proxy: upstream stream interrupted after headers were sent request_id=<id> model=<model> caller=<caller> path=<path> status=<status> cause=<cause> duration_ms=<ms>
nan-proxy: client departure before the terminal completion signal request_id=<id> model=<model> caller=<caller> path=<path> status=<status> duration_ms=<ms>
nan-proxy: response body carried invalid UTF-8 request_id=<id> model=<model> caller=<caller> path=<path> status=<status> invalid_bytes=<n> duration_ms=<ms>
nan-proxy: usage log write failed request_id=<id> model=<model> caller=<caller> path=<path> cause=<cause>
nan-proxy: usage log rotation failed rotation_failures_total=<n>
```

Field values always travel escaped: a byte outside the token set (letters,
digits and `-_.:/`) is percent-encoded as `%XX`, so a client-controlled value
(the model the request named, the request path) can never emit a raw
whitespace or control byte — one failure stays exactly one structured line,
and a benign value travels byte-identical.

- `upstream failure` — a relay-authored upstream failure: a transport failure
  (including the relay's own response-header deadline, which stays
  single-attempt) or a retry-exhausted upstream status. Emitted once per
  request. `cause` is the classified transport cause (`timeout`, `connect`,
  `reset`, `eof`, `other`) or, on a retry-exhausted status, the exhausted
  upstream status; `attempts` is the attempt count that ended the request and
  `status` the status the relay answered with (`502`, or `429` on a 429 cause).
- `upstream stream interrupted after headers were sent` — the stream died after
  the status headers were committed. `cause` is `eof` for a clean end without
  the terminal completion signal, `timeout` for the idle bound, else the
  classified wire error of the failed read. No attempt count: a stream is never
  retried.
- `client departure before the terminal completion signal` — the caller left
  while the stream had not yet carried its terminal completion signal: the one
  departure `nan_proxy_stream_client_left_total` counts and the one that logs.
  A client that closes after the terminal signal is a clean end — no counter,
  no line.
- `response body carried invalid UTF-8` — the forwarded response body carried
  one or more invalid UTF-8 sequences. Emitted once per response however many
  invalid sequences the body held; `invalid_bytes` is the count of invalid
  bytes in the body — never the bytes themselves. A valid response — including
  one whose multi-byte characters straddle read boundaries — never counts, never
  marks the record and never warns.
- `usage log write failed` — a usage record the log could not append (the
  refusal record and the forwarded-request record alike). Emitted once per
  failed record, never swallowed, with the correlation fields that apply and a
  `cause` carrying only the file's own error text (whitespace collapsed to
  underscores) — never a record body or a credential. Moves
  `nan_proxy_usage_write_failures_total`.
- `usage log rotation failed` — a rotation the logger could not complete. A
  process-level fact: the line carries no request fields, it is warned once
  when the observed delta changes — never once per request — and the log stays
  open and keeps receiving records. Moves
  `nan_proxy_usage_rotation_failures_total`.

Every line carries the correlation fields that apply: `request_id` (the value
the response's `X-Request-Id` carries), `model` (omitted when the request named
none), `caller`, `path`, `status`, `cause`, `attempts` and `duration_ms` where
they exist — a field that does not apply is absent, never a phantom. `status`
carries one meaning everywhere — the status the relay answered with on the
wire: on a relay-authored `upstream failure` line that is the relay's own
classified answer (`502`, or `429` on a 429 cause — never the exhausted
upstream status), decided once in `relayAnsweredStatus` in
`internal/relay/relay.go`, which both the warn line and the written error
derive from; on the forwarded-stream lines (interrupted, departure, invalid
UTF-8) the relay answers nothing of its own, so it is the status the
upstream's answer already carried (e.g. `200`). `caller` is the metering
identity the usage record already carries: `cred:<fingerprint>` for a request
with an `Authorization` header, `ip:<address>` without one. A line never
carries a request or response body, a header or a credential.

## Sweep and capture limits

The relay bounds its own memory in two ways, both configurable through the
`NAN_PROXY_*` environment (S4/T4 config drift; the defaults are the
historical literals, so an unconfigured relay behaves identically):

| Variable | Default | Meaning |
| --- | --- | --- |
| `NAN_PROXY_SWEEP_INTERVAL` | `10m` | how often the idle-caller sweep runs (Go duration, e.g. `30s`, `1h`) |
| `NAN_PROXY_SWEEP_MAX_IDLE` | `1h` | how quiet a caller must be before the sweep evicts its window |
| `NAN_PROXY_CAPTURE_LIMIT` | `16384` (16 KiB) | the telemetry capture bound: the request prefix and response tail kept per request for the usage record |

A value that is set but unreadable or non-positive stops the process with a
message naming the variable, never a silent fallback: a zero sweep interval
would spin and a zero idle bound would evict every caller the moment it went
quiet. The startup line states the sweep in force
(`sweeping idle callers every <interval> (max idle <idle>)`).

Raising or lowering the relay without code changes is an environment edit and
a restart — the same "fine adapter" deal omlx's config keys give:

```bash
# Tighter memory bounds and a smaller capture for a quiet deployment:
NAN_PROXY_SWEEP_INTERVAL=5m \
NAN_PROXY_SWEEP_MAX_IDLE=30m \
NAN_PROXY_CAPTURE_LIMIT=8192 \
NAN_PROXY_USAGE_LOG=/var/log/nan-proxy/usage.jsonl \
NAN_PROXY_USAGE_LOG_MAX_BYTES=16777216 \
  ./bin/nan-proxy --gates gates.json
```

## Metrics

`/metrics` exposes one line per fact. By default every counter is a total
since the process started; with `NAN_PROXY_METRICS_STATE` naming a snapshot
file, a loaded snapshot seeds the counters and every `nan_proxy_*_total` line
becomes cumulative across restarts (below): `nan_proxy_requests_total`
(requests that reached a served route, refusals included), `nan_proxy_rejected_concurrency_total` (every slot held —
instant, queue-full and expired waits alike), `nan_proxy_queued_total` (requests
that had to wait for a slot at least once, whether the wait ended in admission,
a timeout refusal or a client departure), `nan_proxy_rejected_rate_total`
(per-caller per-minute budget), `nan_proxy_rejected_budget_total` (image budget),
`nan_proxy_upstream_transport_failures_total` (forwarded attempts the upstream
never answered), `nan_proxy_upstream_error_responses_total` (forwarded attempts
answered with `429` or any `5xx`, not `402`/`404`),
`nan_proxy_upstream_retries_total` (retry decisions fired on forwarded
requests — each retryable upstream failure that triggered another attempt),
`nan_proxy_retry_exhausted_total` (requests answered with the relay's own
classified error because the retry budget was spent, the retry could not be
re-acquired under the gates, or the idempotency gate kept the request
single-attempt),
`nan_proxy_stream_interrupted_total` (stream died after the status headers were
sent with a live request context, ended without its terminal completion signal,
or was aborted by the idle bound), `nan_proxy_stream_client_left_total`
(stream ended because the caller left before the body did **and before the
stream carried its terminal completion signal** — a client that closes after
the signal is a clean end and moves no counter) and
`nan_proxy_response_invalid_utf8_total` (forwarded responses whose body carried
invalid UTF-8 — one per response however many invalid sequences it held; a
valid body, including a multi-byte character split across reads, never moves
it), `nan_proxy_usage_write_failures_total` (usage records the log could not
append — one per failed record, each warned),
`nan_proxy_usage_rotation_failures_total` (rotations the logger could not
complete, counted by the delta observed — warned once when it changes, never
per request), `nan_proxy_metrics_state_write_failures_total` (metrics-state
saves the persistence pump could not complete — one per failed save, each
warned with the path and the cause; the pump is never blocked by one) and
`nan_proxy_counters_since_seconds` (whole seconds the counters cover: the
loaded snapshot's `counters_since` window start when one was loaded, the
process start otherwise, and zero when no window start was recorded).

**Persisting the counters across restarts.** `NAN_PROXY_METRICS_STATE` names
the snapshot file that makes the counters survive a restart. The rules:

- **Unset (the default)** keeps the per-process counters exactly as before.
- **Set but empty or whitespace** stops the process naming the variable —
  persistence needs an explicit file path, and an empty one is a typo, never
  "off" (surrounding whitespace is trimmed before the check and before the
  path is used).
- **An unusable path** (a directory that cannot be created, a file that cannot
  be written) degrades to per-process counters with one warning naming the
  path and the cause — never a crash loop.

When the file loads, its snapshot — the `nan-proxy.metrics/v1` schema tag,
`saved_at`, `counters_since` and the counter map under the exact `/metrics`
names — seeds the relay's counters, so every `nan_proxy_*_total` line is
cumulative across restarts and `counters_since` keeps that instant as the
window start `nan_proxy_counters_since_seconds` reports. A missing file is a
clean first start; an unreadable, unparseable or wrong-schema file warns once
and starts at zero — a damaged metrics file never blocks startup, unlike the
image budget's state file, which is a startup error because losing a spent
count would hand a budget back. The file is private (0600), the state
directory is created when needed, and every write is a temp file in the same
directory plus sync plus rename, so a reader sees either the previous
snapshot or the current one, never a half-written record. The persistence
pump attempts a save every 5 seconds, but only when a counter changed since
the last successful save — a quiet process writes nothing; a failed save
warns and leaves the baseline untouched, so the next attempt retries the same
counters instead of losing them.

The common metric names (unified telemetry, ODD T5) are exposed next to them,
mapped from the same counters: `requests_total` (= `nan_proxy_requests_total`),
`requests_failed_total` (the three refusal counters plus the two upstream
failure counters) and `requests_rejected_total` (the three refusal counters).
Every existing name keeps its own line; nothing is renamed. Token totals and
request duration are not in the common set: this proxy keeps no cumulative
token or duration counter — per-request values live in the usage log.

The loop-guard family (below) is additive and appears only when the guard is
enabled: `nan_proxy_loop_guard_enabled`,
`nan_proxy_loop_guard_evaluations_total`,
`nan_proxy_loop_guard_actions_total{action="observe"|"inject"|"stop"}` and
`nan_proxy_loop_guard_detections_total{detector="repeat-signature"|"burn-rate"|"no-progress"|"cycle"}`.

## Loop guard

The relay can embed a loop detector — the same component and the same wire
contract the omlx proxy carries, header names included, so a caller needs no
provider-specific logic. It is opt-in: with no `NAN_LOOP_GUARD_*` set the
relay behaves byte-identically to a build without it (no evaluation, no
header, no metrics). A value that is set but invalid stops the process with a
message naming the variable, never a silent fallback — and the refusal happens
whatever the enabled switch says: a typo is a typo even on a disabled guard.

The guard evaluates one signal per served request, built only from data the
proxy already has: the client-declared `X-Omlx-Tool-Signature` header (the
same header omlx reads) or the request line `METHOD path` as the signature,
the proxy-observed turn and tool counters, and the documented body-size/4
token estimate taken from the request's `Content-Length` — the body is never
read or rewritten, and conversation contents are never parsed. The signal
history is bounded (64 entries). Detectors are pure and compose in a fixed
order — repeat-signature, burn-rate, no-progress, cycle — and the first non-Observe
verdict wins. Evaluation runs before the relay's admission, so a stop refuses
without a slot and without the upstream.

With `NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE` set (opt-in, default off), an
unsigned request stays unknown instead of signing with the request line — the
detectors' unknown handling breaks the run, so ordinary unsigned traffic
cannot false-repeat into inject/stop. Declared signatures keep the full
contract; the default (unset) behavior is unchanged.

The cycle detector (`NAN_LOOP_GUARD_CYCLE`, the additive extension of ODD
loop-guard-adapter) fires when a block of tool signatures repeats at the end of
the signal sequence — the A-B-A-B pattern and longer cycles. For each
candidate period up to `NAN_LOOP_GUARD_CYCLE_MAX_PERIOD` it counts the
trailing consecutive blocks of that length that are element-wise identical;
an unknown signature disqualifies the period, and an all-identical block never
fires cycle (that is repeat-signature's job). It composes last, after
no-progress, and only once the history can hold its worst-case pattern
(`max_period × min_repetitions − 1` entries): until then the detector is
skipped and nothing fires — the existing detectors carry no such prerequisite.
`max_period` is capped at 32 (the same bound the crate's cycle detector
carries), and the prerequisite `max_period × min_repetitions − 1` must fit
the 64-entry history bound (product at most 65): a configuration whose
prerequisite cannot fit stops the process naming the variables (otherwise
the detector would be gated out forever while the metrics listed it
active).

The action contract is the one omlx speaks:

| Action | Wire behaviour |
| --- | --- |
| `Observe` | nothing changes |
| `Inject` | the proxied answer carries the additive header `X-Omlx-Loop-Guard: inject`; the body is never rewritten — the client adapter reads the marker and decides how to deliver the break prompt |
| `Stop` | `409` with the reason in the OpenAI error shape and the header `X-Omlx-Loop-Guard: stop`; the upstream is never called |

The marker reflects the guard's recorded verdict: a request marked `inject`
carries the header on the relay's answer to it, including a limit refusal that
follows the verdict. (omlx sets the marker on the upstream's answer; the
relay's forward/refuse decision is internal to the relay, so nan sets it where
the verdict is recorded.)

The break prompt never rides the wire: it lives in the proxy's config
(`NAN_LOOP_GUARD_INJECT_PROMPT`, defaulting to the same Spanish text omlx
carries) and the client adapter carries its own copy.

| Variable | Default | Meaning |
| --- | --- | --- |
| `NAN_LOOP_GUARD_ENABLED` | unset (disabled) | `1`, `true`, `yes` or `on` enables the guard; `0`, `false`, `no` or `off` keeps it off; any other value stops the process |
| `NAN_LOOP_GUARD_PROVIDER` | `nan` | the provider key the policy belongs to |
| `NAN_LOOP_GUARD_INJECT_PROMPT` | the Spanish break prompt omlx carries | the break prompt the `Inject` action names; never sent on the wire |
| `NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE` | unset (off) | opt-in declared-signature policy: an unsigned request stays unknown instead of signing with the request line, so ordinary unsigned traffic cannot false-repeat; declared signatures keep the full contract |
| `NAN_LOOP_GUARD_REPEAT_SIGNATURE` | unset (not selected) | selects the repeat-signature detector: N consecutive identical tool signatures |
| `NAN_LOOP_GUARD_REPEAT_SIGNATURE_THRESHOLD` | `3` | consecutive identical signatures that trigger `Inject` (>= 2) |
| `NAN_LOOP_GUARD_REPEAT_SIGNATURE_STOP_AFTER` | unset (never stops) | consecutive identical signatures that trigger `Stop` (>= threshold) |
| `NAN_LOOP_GUARD_BURN_RATE` | unset (not selected) | selects the burn-rate detector: input tokens accumulated over a window without a new signature |
| `NAN_LOOP_GUARD_BURN_RATE_WINDOW_SECS` | `60` | the window width in seconds (> 0) |
| `NAN_LOOP_GUARD_BURN_RATE_MAX_TOKENS_IN` | `100000` | input tokens in the window that trigger `Inject` (> 0) |
| `NAN_LOOP_GUARD_BURN_RATE_STOP_AFTER` | unset (never stops) | tokens that trigger `Stop` (>= max tokens) |
| `NAN_LOOP_GUARD_NO_PROGRESS` | unset (not selected) | selects the no-progress detector: turn/tool spans that grow past a limit while the signature stays unchanged |
| `NAN_LOOP_GUARD_NO_PROGRESS_MAX_TURN_SPAN` | `50` | turns without a signature change that trigger `Inject` (> 0) |
| `NAN_LOOP_GUARD_NO_PROGRESS_MAX_TOOL_SPAN` | `100` | tool calls without a signature change that trigger `Inject` (> 0) |
| `NAN_LOOP_GUARD_NO_PROGRESS_STOP_AFTER` | unset (never stops) | span that triggers `Stop` (>= either span limit) |
| `NAN_LOOP_GUARD_CYCLE` | unset (not selected) | selects the cycle detector: a block of tool signatures repeating at the end of the sequence (A-B-A-B and longer cycles) |
| `NAN_LOOP_GUARD_CYCLE_MIN_REPETITIONS` | `2` | repetitions of the cycle that trigger `Inject` (>= 2; the prerequisite `max_period × min_repetitions − 1` must fit the 64-entry history bound, product at most 65, else the process stops naming the variable) |
| `NAN_LOOP_GUARD_CYCLE_MAX_PERIOD` | `4` | the longest cycle period inspected (>= 2, <= 32 — the same bound the crate carries; the prerequisite `max_period × min_repetitions − 1` must fit the 64-entry history bound, product at most 65, else the process stops naming the variables) |
| `NAN_LOOP_GUARD_CYCLE_STOP_AFTER` | unset (never stops) | repetitions that trigger `Stop` (>= min repetitions) |

A documented opt-in setup — the guard on, the declared-signature policy on,
the repeat-signature detector selected:

```bash
NAN_LOOP_GUARD_ENABLED=1 \
NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE=1 \
NAN_LOOP_GUARD_REPEAT_SIGNATURE=1 \
  ./bin/nan-proxy --gates gates.json
```

With `NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE` on, an unsigned request is still
evaluated and counted, but its signature stays unknown — the detectors'
unknown handling breaks the run, so unsigned traffic cannot false-repeat.
Thresholds default as stated above.

A detector parameter set without its selector is refused by naming the
selector: the selector is the one way to select a detector. An enabled guard
with no detector selected is pure telemetry — it evaluates and counts, and
nothing fires. The startup line states the enabled guard
(`loop guard enabled (provider nan, N detector(s))`); a disabled guard states
nothing. When enabled, `/metrics` gains the additive family above — the
last-action fact travels as the per-action counters, since the Prometheus text
format carries numbers, not strings.

**Counters and protection limits.** The `/metrics` family above is the
observable surface. The protection is bounded: the guard sees only declared
signatures, request lines and
proxy-observed counters — never conversation contents — so it detects
repetition it can observe and nothing else; unknown is never zero; a client
that legitimately repeats one signature past the threshold trips
`Inject`/`Stop` by design, because the detector cannot know intent;
`stop_after` is unset by default, so nothing stops unless stated; and the
break prompt never rides the wire — the client adapter must carry its own
copy.

## Capabilities

`GET /capabilities` is the read-only capability probe: it answers a loopback
client with the gate-derived flags the relay enforces, so a caller can ask
"what can you do?" without guessing. It derives from the same `adminRoutes`
table as `/healthz` and `/metrics`, so it is registered and guarded together.
The answer is one JSON object:

- `gate`: the gate the relay enforces — `id`, `kind`, `enforced`, `upstream`.
- `provider`: the gate's provider — `id` and its `models`.
- `routes`: every route the relay serves (the relay's own `Paths` declaration).
- `limits`: the numbers in force — `maxConcurrent`, `requestsPerMinute`,
  `slotTtlSecs`, `queueWaitMs`, `maxQueued`, `maxConcurrentPerModel`; `null`
  for a dimension the artifact left unstated, and the stated defaults for the
  queue dimensions.
- `capabilities`: one boolean per metering dimension — `true` when the
  artifact states a number for it; `queueWaitMs`, `maxQueued` and
  `imageBudget` are always `true` (the relay states defaults for the queue
  dimensions and owns the image budget).
- `imageBudget`: `imagesPerMonth` and `creditsPerDay` in force.

Nothing here carries a credential: the gates artifact holds none, and the
caller's `Authorization` header is never read. Limits come only from the
artifact, as everywhere else.

## Running it in a sandbox

Never point this at your live installation or at the real API while developing:

```bash
SANDBOX=$(mktemp -d)
cp <gates.json> "$SANDBOX/gates.json"
go run ./cmd/nan-proxy --gates "$SANDBOX/gates.json" --listen 127.0.0.1:18083
curl -s 127.0.0.1:18083/healthz
```

## The listen guard: loopback unless the operator opts in

The relay serves `127.0.0.1:8083` by default, and a `--listen` address that is
not loopback (`localhost`, any `127.0.0.0/8` address, `::1`) is refused at
startup: a routable listen address exposes the relay — and the caller
credentials it forwards — to every machine that can reach it, and that has to
be an explicit decision, never an accident. The opt-in mirrors omlx's
`OMLX_ALLOW_INSECURE_BASE_URL`:

| Variable | Default |
| --- | --- |
| `NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN` | unset: a non-loopback `--listen` is refused. `1`, `true`, `yes` or `on` opts in; `0`, `false`, `no` or `off` keeps the refusal; any other value stops the process |

Even with the opt-in, the admin endpoints `/healthz`, `/metrics` and
`/capabilities` answer only a loopback client: a request from a non-loopback
remote address gets `403`. The guard never weakens the existing startup
refusals: no `--gates`,
or a gate with `enforced: false`, still stops the process.

## Operations

The relay is a foreground process that must be running **before** the platform
points the provider at it:

```bash
go build -trimpath -o bin/nan-proxy ./cmd/nan-proxy
./scripts/start.sh <gates.json> 127.0.0.1:8083
```

The startup line names the gate, the upstream and the limits in force, lists
`unstated` for any dimension the artifact left empty, always states the slot-wait
fields `queueWaitMs` and `maxQueued` (stated defaults included), states the image
budget with the state file it uses, and states the retry count and the two
timeouts.
Three refusals are deliberate: no `--gates` (the limits come from the artifact,
never a default), a gate with `enforced: false`, and a non-loopback `--listen`
without `NAN_PROXY_ALLOW_NON_LOOPBACK_LISTEN` (above). `start.sh` is not a boot
service: after a machine restart the relay is down until an operator starts it
again. Limits live in the artifact, not here: changing a number means editing
the platform manifest, re-rendering, and restarting the relay — or
`kill -HUP <pid>` for a change in the `--limits` file (or the artifact when no
override is passed). The counters the budget writes — and, when
`NAN_PROXY_METRICS_STATE` names a snapshot (Metrics, above), the persisted
metrics counters — are the only state this process keeps between restarts.

## Install into Gentle Shell

On macOS, one command installs the relay as a launchd job that Gentle Shell
(Pi-based) can point at:

```bash
bash scripts/install-gentle-shell.sh <gates.json> [--limits FILE] [--wire-pi]
```

The gates artifact comes from the platform render; this repository never writes
it. What it writes: the built binary in `~/.local/bin` (override:
`NAN_INSTALL_PREFIX`); a copy of the gates artifact the job runs against
(override: `NAN_GATES_PATH`); only with `--limits <file>`, a copy of the limits
file (override: `NAN_LIMITS_PATH`; removed on uninstall); a macOS launchd job
listening on `127.0.0.1:8083` with its stdout/stderr in a log file; and, only
with `--wire-pi`, the installed model refresh at
`~/.local/bin/nan-model-sync/sync-models.sh` with its helper beside it (override:
`NAN_SYNC_DIR`) plus a launchd job that runs it at every load and daily at 04:17
local.

A `--limits` file is validated with the relay's own rules before anything is
copied or written — every stated number at least 1, the uniform per-model cap
subdividing `maxConcurrent`, and the removed shapes `maxConcurrentUnlisted` and
a `maxConcurrentPerModel` object refused by name — so an incoherent override is
refused here by name, never left to fail at launchd startup behind a closed port.

Passing the live artifact paths back as the source is accepted and idempotent:
when the gates file (or the `--limits` file) already is its own copy target, the
installer reports it as already in place and still writes the plist, restarts the
job and waits for `/healthz`; `--dry-run` reports the same and writes nothing.
A link to the live file counts as the live file itself — the judgement is
canonical-path equality, not string equality.

Reinstalling is fine canary: a reinstall over a running job never leaves the
port closed nor the old binary silently running. The candidate is verified
before the live binary is replaced — the canary boots it against the artifacts
this install will place, on a spare loopback port, and requires its `/healthz`
(bounded: `NAN_INSTALL_CANARY_ATTEMPTS`, default 10) — so a candidate that
cannot boot never touches the installation. The replacement is atomic (the
candidate lands beside the binary and is renamed into place), and the previous
binary, plist and limits copy are kept as `.prev` beside themselves. The job
restarts bootout-then-bootstrap — bootout is a no-op when the job is not
loaded, and a failed bootstrap (bootstrapping over a still-loaded job is the
"Bootstrap failed: 5" the live reinstall showed) stops the job again and
retries, bounded to 3 — and the install waits for `/healthz` on the job
(bounded: `NAN_INSTALL_HEALTH_ATTEMPTS`, default 15). A job that does not
answer rolls back to the previous binary + plist + limits copy and restarts
them, so the port answers again; the install still exits failing, naming the
cause and the manual `launchctl bootout … && launchctl bootstrap …` restart.
A reinstall without `--limits` after an install that used one removes the
limits copy the previous job named and its `.prev` backup instead of leaving it
orphaned — the new job carries no `--limits` argument — the removal is reported
like every other write and `--dry-run` plans it; the operator's source file is
never touched. `--uninstall` removes the rollback backups with the job.

Resilience knobs set in the environment at install time — `NAN_PROXY_RETRIES`,
`NAN_PROXY_RESPONSE_HEADER_TIMEOUT`, `NAN_PROXY_REQUEST_TIMEOUT`,
`NAN_PROXY_STREAM_IDLE_TIMEOUT`, `NAN_PROXY_BUDGET_STATE`,
`NAN_PROXY_USAGE_LOG`, `NAN_PROXY_METRICS_STATE` and the whole
`NAN_LOOP_GUARD_*` family — are persisted in the job's plist
(`EnvironmentVariables`, verbatim and XML-escaped). The install summary
states the loop-guard enabled switch and the install paths; the break prompt
value never appears in the installer's stdout or stderr. The plist is
regenerated from the installer's environment on every run: a reinstall
without the variables drops them — the job falls back to the relay's own
defaults — so restate them to keep them. `--dry-run` prints the plan without
writing; `--listen` changes the address; `--no-build` reuses `bin/nan-proxy`;
`--pi-only` does only the Pi step. The full forwarded list is the installer's
help text.

The installed job persists the metrics counters by default too:
`NAN_PROXY_METRICS_STATE` takes `~/.local/state/nan-proxy/metrics.json` when
the environment does not set it, so the job's `/metrics` counters survive a
restart — the relay opens the file 0600 and writes it only when a counter
changed (setting the variable at install time points the job elsewhere).

The installed job records the usage log by default: `NAN_PROXY_USAGE_LOG`
takes `~/Library/Logs/nan-proxy-usage.jsonl` when the environment does not set
it, so per-request status codes are on disk for diagnosis — the evidence the
relay's own stdout log does not carry. The relay opens the file 0600 and
rotates it at `NAN_PROXY_USAGE_LOG_MAX_BYTES` (default 64 MiB); setting
`NAN_PROXY_USAGE_LOG` at install time points the job elsewhere, and the off
switch (`off`, `0`, `false`, `no`, case-insensitive, surrounding whitespace
ignored — the same value the relay matches, and the installer's summary
judgement trims the same Unicode whitespace family the relay's
`strings.TrimSpace` does, via `python3`'s `str.strip()` — already an installer
dependency — so a non-breaking-space-padded value is judged off in the summary
too) turns it off — the relay records
nothing and creates no file, and the installer summary reports the off switch
instead of a path.

After editing the installed limits copy, reload the running job in place with
`kill -HUP <pid>`. Wire Gentle Shell / Pi: the nan provider's base URL is
`http://127.0.0.1:8083/v1`; the credential stays the caller's own `Authorization`
header — the relay never stores a key. With `--wire-pi` the catalog is also
refreshed once during the install. Rotate the artifact by re-rendering it and
running the installer again with the new file.

Uninstall: `bash scripts/install-gentle-shell.sh --uninstall [--unwire-pi]`
stops the job and removes the plist, the binary, the limits copy the installed
job names and the rollback backups (`.prev`); the budget state file is left
alone, and `--dry-run` plans all of it, naming the limits `.prev` backup it
removes with the job. `--unwire-pi` restores the previous `baseUrl` and, with `--uninstall`,
also removes the daily refresh job.

## Refresh the Pi model list

Pi's `providers.nan` block carries a model list, and the metered provider adds
and retires models. One command reads the list the documented NaN models endpoint
serves — `GET https://api.nan.builders/v1/models` — with the keychain key, and
rewrites only `providers.nan.models`:

```bash
bash scripts/sync-models.sh --dry-run      # report the plan, write nothing
bash scripts/sync-models.sh                # update the provider's model list
bash scripts/sync-models.sh --allow-empty  # accept an empty list on purpose
```

The refresh reads the vendor endpoint directly, not the local relay, so the relay
need not be running. It rewrites only `providers.nan.models`; every other
provider, key and the file's key order keep their values. A model the endpoint
still serves keeps every field it already has (`name`, `reasoning`, `cost`,
`contextWindow`, `maxTokens`, `input`, anything hand written) — never replaced,
even when the endpoint contradicts them; a field the entry does **not** have is
filled from the endpoint's metadata. Every run states what it would change:
`added:`, `filled:`, `removed:`; `--dry-run` prints the same plan and writes
nothing. The credential comes from the macOS keychain, never from the file; a
byte-identical result means no write at all; the previous file is copied once to
`models.json.bak.<timestamp>-<microseconds>` before a change; the write is
atomic, keeps the original file mode, and follows a symlinked target.

### What a newly discovered model carries

A model this refresh adds is derived from the fields the endpoint states about
it — plus a conservative floor for a number it does not state, and nothing else:
`name` from `display_name`/`name`/`id`; `input` from `supports_vision` (`true`
gives `["text", "image"]`, `false` gives `["text"]`, absent leaves the field
out); `contextWindow` from `context_window`/`max_input_tokens` (the first
positive integer stated, minus `max_output_tokens` when `max_tokens_semantics`
is exactly `"total"`, `128000` when none is stated); `maxTokens` from
`max_output_tokens` (a positive integer only, `4096` when none is stated);
`reasoning` from `supports_reasoning` (the stated boolean). Everything else the
vendor publishes (`cost`, tool-support flags, reasoning level names, audio,
envelope fields) is dropped: Pi has no field for it or the semantics differ. An
existing entry gains only absent fields, filled in this order: `name`, `input`,
`contextWindow`, `maxTokens`, `reasoning`.

### What it refuses instead of guessing

Nothing is written on any of these paths, and the file stays byte-identical
(`sync-models: <path>/models.json was not modified`): a model list that is empty,
silent, malformed, or answered with any status other than `200` (`--allow-empty`
covers only the endpoint reporting zero models, never a silent body); a
`models.json` that cannot be merged safely, or has no `providers.nan` block at
all (run the installer with `--wire-pi` first); a model-list URL that is neither
a loopback host nor the known NaN models endpoint (exact match; the only escape
is `NAN_MODEL_SYNC_ALLOW_URL`, a test-only variable that names one exact URL);
no usable credential.

| Variable | Default |
| --- | --- |
| `NAN_PI_MODELS_PATH` | `~/.gentle-shell/agent/models.json` (same as the installer) |
| `NAN_MODEL_SYNC_URL` | `https://api.nan.builders/v1/models` |
| `NAN_MODEL_SYNC_TIMEOUT` | `10` seconds per request |
| `NAN_SYNC_INSTALL_TIMEOUT` | `20` seconds; the installer's bound on the one refresh it runs right after `--wire-pi` |
| `NAN_MODEL_SYNC_ALLOW_URL` | unset; one exact URL the guard accepts in addition to a loopback host and the known endpoint |
| `NAN_API_KEY` | unset; the key on the command's environment, which wins over the keychain |

### The credential

Two sources, in this order, and nothing else: `NAN_API_KEY` when set and
non-empty, otherwise the macOS keychain: `security find-generic-password -s
NAN_KEY -w`. With neither source holding a key the helper refuses and writes
nothing, naming the keychain item and never printing the key.
`providers.nan.apiKey` in `models.json` is never a credential source, and the
key is never printed, logged, written to a backup or a model list, put in the
plist, or passed in any argv.

### When the model list refreshes

The refresh runs at install (`--wire-pi`, after the base URL is wired and before
the job is loaded), at every launchd load of the installed job, daily at 04:17
local, and on demand (`bash ~/.local/bin/nan-model-sync/sync-models.sh`, or
`bash scripts/sync-models.sh` from this checkout). There is no per-app-open
hook: an already-open session keeps its catalog until the next load, the next
04:17 run, or the manual command. The refresh at install is bounded
(`NAN_SYNC_INSTALL_TIMEOUT`) and never fatal: when it cannot complete, the
installer says so and **keeps the `baseUrl` wiring**. The manual command, the
job and the install-time run share one code path, so none of them adds a second
writer.

## Tests

```bash
go vet ./... && go test ./...
bash scripts/tests/pi-wire.sh
bash scripts/tests/limits-wiring.sh
bash scripts/tests/same-file-artifacts.sh
bash scripts/tests/model-sync.sh
bash scripts/tests/reinstall-safety.sh
```

Tests never dial the real provider: every upstream is an `httptest` server, and
no test binds outside loopback. Budget state is kept in each test's own
`t.TempDir()`. The shell suites keep every path they touch under one `mktemp -d`
directory, point `HOME` into it, and reach no real `models.json`, no
`~/.local/bin` and no live launchd job.

## License

MIT — see [LICENSE.md](../../LICENSE.md).
