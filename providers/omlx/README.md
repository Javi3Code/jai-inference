# omlx-client

A terminal client for a local OMLX server: prompt it with reasoning and
sampling control, read its counters, keep a Pi provider catalog in sync, and
put a rate-limited proxy in front of it. It augments the `omlx` CLI, never
replaces it, and is named `omlx-client` so it never shadows `omlx` on `PATH`.
It talks to the server's OpenAI-compatible API on the server's own host, port
and `/v1` path. One binary, `serde_json` plus the `rate-limiter-adapter` crate
from this monorepo, no async runtime.

```bash
cargo build --release     # -> target/release/omlx-client (workspace root or here)
bash bash/install.sh      # PATH + shell block + machine config
omlx-client doctor        # is everything wired?
```

## Contents

- [Install](#install)
- [One model server per host](#one-model-server-per-host)
- [Commands](#commands)
- [Context limits](#context-limits)
- [Priority field (reserved)](#priority-field-reserved)
- [Configuration](#configuration)
- [Shell extension](#shell-extension)
- [Integrations](#integrations)
- [Verification](#verification)
- [Limits](#limits)
- [Credits and license](#credits-and-license)

## Install

| Flag (`bash bash/install.sh`) | Effect |
| --- | --- |
| `--dry-run` | print the whole plan, change nothing |
| `--no-build` | skip `cargo build --release` — the explicit opt-out that reuses the existing candidate even when it is stale |
| `--no-canary` | skip the canary only; preflight, replace and verify still run |
| `--launchd` | install or refresh a macOS launchd agent that runs `omlx-client serve` |
| `--uninstall` | remove the binary, the rc block, the subagent and its routing key |
| `--prefix DIR` | install prefix (default `~/.local/bin`) |

It builds when needed: the build step rebuilds when the release candidate is
missing **or any file it links has an mtime not older than the candidate's** —
every file under the crate itself plus every path dependency in its
`Cargo.toml` (e.g. `rate-limiter-adapter`, `loop-guard`), with `target/` and
`.git` pruned — so a deploy never ships a binary older than the crates it
links, and a source edited in the same second as the candidate build also
counts as stale; only `--no-build` reuses a stale candidate. It installs the binary,
appends a sourced block to your
shell rc (`~/.zshrc`, `OMLX_RC_FILE`), creates the client config if missing
(`OMLX_CONFIG`), and installs the `omlx-docs` subagent when a Gentle install is
present. Idempotent; `bash bash/init-config.sh` writes the config alone.

An upgrade proves itself before replacing anything: **preflight** (a missing or
non-executable candidate ends the run non-zero) → **canary** (the candidate
listens on a disposable port from `OMLX_CANARY_PORT`, `18811` by default, and
answers `GET /healthz` and `GET /v1/models` with 2xx) → **replace** (renamed
onto the served binary, never copied over; the previous one is kept for
rollback) → **verify** (agent restarts with `launchctl bootout` + `bootstrap`;
`/healthz` on the served port must answer within `OMLX_VERIFY_ATTEMPTS`, default
40) → **rollback** on failure.

## One model server per host

Never start a second `omlx serve` / `omlx-server` instance: a second instance
shares the same `~/.omlx` (settings, model registry, SSD cache) and splits
unified memory with the first. `omlx-client serve` on `:8082` is a loopback
forwarder, not a second server: it loads no models.

## Commands

| Command | What it does |
| --- | --- |
| `omlx-client chat [flags] <prompt...>` | one prompt, streamed by default |
| `omlx-client models [--status] [--json]` | what the server is serving; `--status` adds read-only residency and device status |
| `omlx-client stats [--json] [--usage]` | the server's own counters |
| `omlx-client config [--json] [--show-key]` | which layer supplied each setting |
| `omlx-client setup [--model ID] [--yes] [--dry-run]` | set the default model in the config |
| `omlx-client doctor [--json]` | check config, key, server, model, endpoints, proxy (when configured), Pi wiring |
| `omlx-client e2e [--profile quick\|full] [--model ID] [--admission-tokens N] [--json] [--require-server]` | the read-only probe harness: proves the local server works, never starts one |
| `omlx-client capabilities [--json]` | what the local stack supports: the registered models and which optional capabilities (embeddings, vision, audio) have a model; read-only |
| `omlx-client serve [--port N] [--request-log PATH]` | the rate-limited forwarding proxy (port 8082 by default) |
| `omlx-client --version` / `--help` | version / usage |

Every subcommand takes `-h`/`--help`; exit is `0` on success and `1` on any
error (`e2e` is the exception, with its own contract below).

### chat

Words are joined with spaces; no words reads stdin; a bare `-` reads stdin
explicitly. Flags: `-m`/`--model`, `-s`/`--system` or `--system-file`,
`--reasoning-effort`, `--thinking-budget`, `--no-thinking`, `--max-tokens`,
`--temperature`, `--top-p`, `--top-k`, `--seed` (sampling, passed through),
`--stop` (repeatable), `--priority <N>` (integer `0-9`, reserved for a future
scheduler — see [Priority field](#priority-field-reserved)), `--no-stream`,
`--json` / `--envelope` (raw upstream JSON
/ one `{model, text, usage}` object, both implying `--no-stream`), `--stats`
(token usage and speed on stderr).

### models / stats / config / setup / doctor

- `models`: shows `ID`, `TYPE` (`model_type`) and `CONTEXT` (`max_model_len`);
  `--status` adds read-only residency/device status, `--json` prints
  JSON. Load/unload/pin stay `omlx`'s job. Older servers without these endpoints
  (404) need OMLX 0.8+ and an admin key.
- `stats`: reads `/admin/api/stats`, plus `/admin/api/usage` with `--usage`;
  `--range <R>` (`today`, `yesterday`, `7d`, `30d`, `90d`, `month`) and
  `--model <ID>` restrict the usage summary and imply `--usage`. Admin endpoints
  need OMLX 0.8+ and an admin key.
- `config`: resolved config file, base URL and source, key presence and source,
  default model, endpoint names; the key itself only with `--show-key`.
- `setup`: writes the `model` key of an existing config file and nothing else;
  needs a reachable server; without a terminal pass `--model` or `--yes`.
- `doctor`: config, key, server, default model, endpoint names, the serve proxy
  (only when the config names a `serve.port`) and Pi's `models.json`. Lines are
  `ok`/`warn`/`FAIL` plus a `next:` action; warnings do not fail the run; it
  never mutates anything.

### e2e

Strictly read-only: never starts, stops or reloads a server, never loads or
unloads a model, never prints the key. `--profile quick|full` (`quick` default:
health, models, chat; `full` adds stream, tools, admission); `--model <ID>`
(default: the config, then the first served id); `--admission-tokens <N>`
(default `8000`, calibrated through `/tokenize`); `--json` (one
`{ok, server, exit_code, probes}` object on stdout); `--require-server` (report
"no server" as exit `1` instead of the informational exit `2`).

Probes report `pass`, `fail` or `skip`: `health`, `models`, `chat` (non-null
content and a usage block), `stream`, `tools` (`finish_reason: tool_calls`),
`admission` (an `--admission-tokens` prompt accepted with HTTP 200), and
`embeddings`/`vision`/`audio`, always an honest `skip` — the harness never loads
a model to find out.

| Exit | Meaning |
| --- | --- |
| `0` | every probe passed or skipped |
| `1` | a probe failed, the configuration did not resolve, or no server with `--require-server` |
| `2` | no server listening (`--require-server` upgrades it to `1`) |
| `3` | more than one `omlx-server` process; no flag can suppress it |

### capabilities

The read-only capability probe: reads the model list once and reports which
optional capabilities (`embeddings`, `vision`, `audio`) have a registered
model, naming the model that would serve it. Same needles as the `e2e`
capability probes, so the two never disagree. `--json` prints
`{"ok", "base_url", "models", "capabilities": {embeddings|vision|audio:
{"supported", "model"}}}`. Never starts a server, never loads a model, never
prints the key; exit `0` on success, `1` on any error.

### serve

A forwarding proxy in front of the OMLX server: forwarding + limits + `/healthz`
+ `/stats`, nothing else. `--port` beats `serve.port` in the config chain, which
beats `8082`. `--request-log PATH` appends one JSON line per forwarded request
(a `usage/v1` record: `ts`, `model`, `status`, `wait_time_ms`, `usage_seen`,
`prompt_tokens`/`completion_tokens` and the optional `cached_tokens`/
`reasoning_tokens` when the upstream usage block is parseable — the token keys
stay absent, never zero, when it is not). `ts` is UTC RFC3339 with fixed
microsecond precision (`2026-02-10T12:34:56.123456Z`), so two identical
requests in the same second emit different lines — a consumer that dedupes by
line hash never drops a row. Without the flag the durable default
`~/.omlx/omlx-requests.jsonl` applies, so the usage/v1 source exists without
configuration. Bodies, headers and credentials are never logged. The log is
bounded: when the next line would pass 64 MiB the file rotates to `<path>.1`
(replacing any previous rotated file) and a fresh one opens; a rotation that
cannot complete keeps the existing file open, lands the line through it and
counts (`rotation_failures`), never silencing the log. A failed append loses
its line: it counts (`write_failures`), warns once per failure episode on
stderr — the warning re-arms on the first success — and never breaks serving;
both counters are visible on `/stats` under `request_log`.

Two data sources, two roles: `/stats` (and the `X-Omlx-Limiter-In-Use`
header) is the **live** state — the limiter's effective limits and counters,
the single source of truth; the request log is the **historical** per-request
record (`~/.omlx/omlx-requests.jsonl` by default, `--request-log PATH` to
move it). Read live state from `/stats`, history from the log — never average
the two.

- **Forwarding**: requests go to the configured base URL with this binary's own
  credentials — the client's key never reaches the upstream; responses stream
  byte for byte, SSE cadence preserved; bodies and history are never rewritten,
  so the server's prefix cache stays intact. A client-supplied `priority` field
  is forwarded unchanged and inert (see [Priority field](#priority-field-reserved)).
- **Client disconnect** (ODD omlx-cancellation T1, S4/S5): a client that
  closes its socket mid-stream (FIN or RST) is noticed while the proxy waits
  for the upstream — the response-head wait included — within one poll
  interval (~250 ms), not at the next chunk write and never at the 600 s read
  timeout: the upstream connection closes, the lease and the reservation
  settle at that moment, and the interrupted stream lands in the request log
  (the status the wire carried, `usage_seen` honest). The probe is a
  non-consuming `peek` on the connection's read clone — it never consumes
  client bytes and needs no second thread; a live client is never
  interrupted spuriously: a genuinely idle upstream still fails only at the
  read-timeout budget, and a slow-but-alive stream is untouched.
- **Limits**: concurrency/RPM via `jai-inference-rate-limiter-adapter`, plus
  optional token-aware admission (`max_tokens_per_minute`): a chars/4 estimate
  plus `max_tokens` is reserved against a sliding one-minute budget **before**
  taking a concurrency lease, and on completion the real charge is settled from
  the upstream usage block (or the same heuristic over the response body).
  Beyond a limit a request **blocks** (backpressure), it does not fail. The
  exceptions are `serve.max_connections` (config file or `OMLX_SERVE_JSON`,
  default 256; `0` opts out to unbounded): beyond it a connection is
  answered `503`; and a bounded `limits.max_waiters` queue: a caller that
  would have to park into a full queue is shed at once with `503` +
  `Retry-After: 1`. The connection gate covers every connection, including
  the admin surface: during full saturation `/healthz` and `/stats` also
  answer `503` — treat that as backpressure, not as server death, and never
  auto-restart the proxy on a health failure during saturation (a restart
  would drop in-flight generations). The 256 default is sized against the
  default limits (16 active + 128 parked): a deployment that raises
  `limits.max_waiters` or `limits.max_concurrent` past the defaults hits the
  connection gate before the admission queue and loses the `Retry-After: 1`
  queue-shed signal — raise `max_connections` accordingly. Upstream failures
  are `502`. The limiter also carries the R6 enforcement surface: `limits.mode`
  (`"enforce"` default, `"shadow"` admits every request immediately while
  keeping the accounting), `limits.enforce_permille` (`0..=1000`, default
  `1000`: the fraction of admissions enforcement applies to, evenly spread)
  and the runtime kill switch (`RateLimiter::set_enforced`, not wired to a
  config key). An unknown `mode` or an out-of-range permille fails startup
  with an actionable message naming the key. The opt-in `adaptive` block
  (default off) turns on the adaptive overload controller — see
  [Adaptive overload control](#adaptive-overload-control).
- **Upstream retry/backoff** (ODD omlx-retry-backoff, S1/S3/S4; idempotency
  gate ODD jai-inference-audit-2026-12-20 T3, S3): **off by default** (S1,
  review-external-0.2.0) — enable with `serve.retry.enabled: true`. When
  enabled, retries are gated on idempotency — a retryable upstream failure
  is retried **only when the inbound request carries a syntactically valid
  `Idempotency-Key` header**:
  present, non-empty, at most 255 bytes, every byte visible ASCII
  (`0x21..0x7E` — no CR/LF, no control characters, no space). The header
  travels upstream unchanged (the proxy forwards the caller's own headers and
  never consumes, renames or rewrites it — ADR 0003); the proxy verifies the
  header's presence and format only, never the upstream's idempotency
  semantics — the caller supplies the guarantee. A missing or invalid key
  means a single attempt even on a normally retryable failure, answered with
  the proxy's own classified error (the message names the gate), never the raw
  upstream body. With the gate open the budget applies: the triggers are an
  upstream `5XX` response — except `501`/`505`, which name a permanent defect
  no retry would change — and a connection-level transport failure (connect
  refused/reset, EOF); the proxy's own response-header deadline
  (`header_timeout_secs`) stays single-attempt, and `429` is not a trigger (the
  upstream's `Retry-After` is forwarded for the client to back off on). The
  wait is a capped exponential backoff with full jitter (base 250 ms, max 2 s);
  an upstream `Retry-After` in whole seconds is honored, capped at 30 s.
  `max_retries` defaults to 2 (`0` disables the retry path) and `enabled`
  defaults to **false** — retries are opt-in, configured under
  `serve.retry`. A retry happens only
  **before** the first upstream byte is forwarded; a stream already started is
  never un-sent. The admission lease is released during the backoff wait and
  re-acquired before the next attempt — if re-acquisition fails under the gates
  the request is answered with the last upstream response or a classified
  upstream-failure error. A client disconnect during the wait aborts the retry.
  The decisions land on `/stats` as `upstream_retries` and `retry_exhausted`.
- **Backpressure headers**: responses that reached the limiter carry the
  headers below; a shed lease refusal also carries `Retry-After: 1`.

| Header | When it appears | Meaning |
| --- | --- | --- |
| `X-Omlx-Queue-Wait-Ms` | every response that reached the limiter | milliseconds the request blocked in admission — token budget, then lease; 0 when it did not queue |
| `X-Omlx-Limiter-In-Use` | every response that reached the limiter | `in_use/max_concurrent` — the **live effective** `max_concurrent` from the limiter snapshot of the pool the request resolved to (a configured model's pool when its model id is listed in `limits.models`, the default pool otherwise — ODD omlx-per-model-limits T2), the same pair `/stats` reports, so a runtime setter is reflected immediately |
| `Retry-After: 1` | a shed lease refusal | retry after one second |
| `RateLimit-Policy: "omlx-rpm";q=<limit>;w=<window seconds>` | every response the proxy emits itself, whenever the adapter has an RPM policy | the RPM policy (IETF draft-12 structured header) |
| `RateLimit: "omlx-rpm";r=<remaining>;t=<seconds until reset>` | the same responses | remaining grants and seconds until reset — `0` when the window holds no grant; integer seconds, ceil for `t`; ASCII, quoted per Structured Fields |
| `X-Omlx-Loop-Guard` | a proxied answer the loop guard injected (`inject`), and a loop-guard stop refusal (`stop`) | the loop-guard action marker; the break prompt itself is never written into the body — see [Loop guard](#loop-guard) |

The proxy's own responses include the proxied answers (the `502` that stands
in for a failed proxying included) and its own refusals (request hygiene,
the `408` head-deadline refusal, `413`/`501`, and the `503`
overload refusals). The structured headers are absent when RPM limiting is
off, and `/healthz` and `/stats` answer locally, unthrottled and without a
slot, never carrying them.

A refusal that rejects a request body without reading it — the in-flight
budget `503` and the size `413` — drains the announced body before it closes,
so the close is a clean `FIN` and the client receives the well-formed refusal
instead of an RST-truncated empty one. The drain is bounded: it reads at most
1 MiB and waits at most 100 ms; beyond the cap or the deadline the close stays
as it was, so a huge announced body never turns a refusal into a read bomb.

`/stats` reports:

| Key | Meaning |
| --- | --- |
| `requests_served` / `errors` | the proxy's own served and failed counters |
| `upstream_retries` / `retry_exhausted` | retry decisions fired, and requests whose retry budget was spent, whose lease re-acquire failed under the gates, or whose idempotency gate kept the request single-attempt (ODD omlx-retry-backoff S3/S4; gate ODD jai-inference-audit-2026-12-20 S3) |
| `common.requests_total` | every request that reached the serving surface, refusals included (a unified-telemetry name both proxies share) |
| `common.requests_failed_total` | the `errors` counter, under the unified-telemetry name |
| `common.requests_rejected_total` | limiter `shed_total` + `timed_out_total` |
| `window.count` / `window.avg_ttft_ms` / `window.min_ttft_ms` / `window.avg_tok_s` | the bounded recent window over the last 64 requests |
| `limiter.in_use` | admissions currently in use |
| `limiter.max_concurrent` | the **live effective** concurrency from the limiter snapshot — the single source of truth: after `POST /admin/limits`, `POST /admin/admission/unblock` or adaptive adaptation it reports the new limit, never the startup-configured one (the configured value lives in the config `limits` block) |
| `limiter.rpm_limit` | the effective RPM cap (additive; `null` when RPM limiting is off) |
| `limiter.admitted_total` / `limiter.shed_total` / `limiter.timed_out_total` / `limiter.shadow_blocked_total` / `limiter.wait_nanos_total` / `limiter.oldest_wait_ms` | the adapter counters |
| `limiter.enforced` | the kill-switch state |
| `models.<model>.*` | present only when a `limits.models` map is configured (ODD omlx-per-model-limits T2): one entry per configured model id carrying the same limiter fields the top-level `limiter` section carries — `in_use` (the pool's own live counter), `max_concurrent`, the adapter counters, `enforced`, `rpm_limit` — read live from that pool's own `Stats`, so a runtime setter or a shed on the pool moves it immediately; plus a `tokens` block (`reserved`, `max_tokens_per_minute`) when the model carries its own budget — a model whose block names no `max_tokens_per_minute` keeps the default budget and carries no `tokens` block here. No `models` map configured: no section, byte-identical `/stats` |
| `tokens.reserved` / `tokens.max_tokens_per_minute` | the token reservation |
| `tokens.prompt_tokens_total` / `tokens.completion_tokens_total` / `tokens.reasoning_tokens_total` / `tokens.cached_tokens_total` | what was actually served, accumulated from the settled per-request usage block — never the reserved budget; a request whose upstream sent no usage block counts nothing |
| `adaptive.*` | present only when the controller is enabled: `enabled`, `pressure_score` (the EWMA-smoothed score, `null` before the first scored sample), `raw_score`, `effective_max_concurrent`, `effective_max_requests_per_minute`, `paused`, `consecutive_extreme`, `ticks`, plus the sampler health fields `sampler_bin` (the resolved pathname, `null` when unconfigured), `sampler_status` (`ok` — the most recent sample was fresh; `stale` — the most recent call failed and the cached last good reading served; `unavailable` — no fresh reading carrying host evidence has ever been produced), `sampler_readings` (fresh readings carrying host evidence; 0 = never) and `sampler_stale` (the most recent sample was a cached replay) |
| `loop_guard.*` | present only when the loop guard is enabled: `enabled`, `provider` (the policy's provider key), `last_action` (`observe` / `inject` / `stop` — the most recent verdict), `last_reason` (the stop reason, `null` unless the last action was a stop), `evaluations` (how many requests the guard has evaluated), `detectors` (the active detector names in evaluation order) and `fired` (each active detector's count of non-`Observe` verdicts, 0 before any fire) — see [Loop guard](#loop-guard) |

Additive: every pre-existing field keeps its own value — the reservation
fields, the `common` names and the `adaptive` section are all additive.

Limits layer, first match wins per field: `OMLX_LIMITS_JSON` > the config file's
`limits` > defaults (`max_concurrent: 16`, no RPM cap, no token cap, `slot_ttl:
600s` = the read timeout, no waiter-queue bound, `mode: "enforce"`,
`enforce_permille: 1000`, `adaptive` disabled).

### Per-model limits

`limits.models` maps a model id to the limit keys it overrides, so a dedicated
system routed through the same provider — rerank, embeddings — carries its own
pool instead of sharing the LLM's concurrency/rate/token limits. Each entry
overrides **only the keys it names**: `max_concurrent`,
`max_requests_per_minute`, `max_tokens_per_minute`, `max_waiters` — every
unnamed key (and an explicit `null`, the conventional unset marker) inherits
the top-level `limits` value. A model absent from the map uses the top-level
`limits`, and every request whose model id is not listed uses the default pool.

```json
{
  "limits": {
    "models": {
      "bge-reranker": { "max_concurrent": 2, "max_requests_per_minute": 60 },
      "embed-xyz": { "max_concurrent": 4 }
    }
  }
}
```

The same `models` object rides `OMLX_LIMITS_JSON` like every other limit key —
the environment layers above the config file per model and per key. Default:
no `models` map, today's behavior exactly. An empty model id, a non-object
`models` object or entry, an unknown key inside an entry, or a set-but-invalid
value is refused at startup naming `limits.models.<model>.<key>` — never
silently defaulted.

Serve side (ODD omlx-per-model-limits T2): the proxy builds one pool per
configured model id at startup — its own `RateLimiter` from the model's
effective limits, plus a `TokenBudget` when the model's block names
`max_tokens_per_minute` (a block without one keeps the default budget). A
degenerate per-model limit fails startup naming the model, like the default
pool's. Admission resolves the request's model id — parsed from the body
before any admission decision — to that pool, and the pool's own live state
(the limiter's `Stats` plus the pool's in-flight counter) is what `/stats`
reports: a model with `max_waiters: 0` sheds its second concurrent request
`503` while the default pool still admits, for example. A model id absent
from the map (or an absent model id) uses the default pool and budget,
exactly as before. `/admin/limits` and `/admin/limits/reset` accept an
optional `model` field tuning or restoring that pool (unknown id: `400`
naming it, nothing changes; the response reports the affected pool), and the
adaptive controller keeps governing only the default pool — it never
rewrites a per-model pool's limits (S6): a model's limits change only
through `/admin/limits` or a config edit.

### Adaptive overload control

An opt-in bounded adaptive controller inside the proxy (no new service, no
new binary, no new thread). Enabled with `limits.adaptive.enabled: true`
in the config file or `OMLX_LIMITS_JSON`; **default off — byte-identical
behavior without it** (no sampling, no limit adaptation, no `adaptive`
section in `/stats`).

- **Signals** (each bounded `[0,1]`, unknown never treated as zero):
  GPU utilization %, VRAM usage %, memory pressure level/word (from the
  local `OSMonitorApp --system-stats --json` surface), limiter occupancy
  (`in_use`/effective `max_concurrent`), queue depth (oldest parked wait)
  and token throughput (deltas of the cumulative token counters). The
  score is the weighted average over the signals present; an all-unknown
  sample is no evidence — the score stays `null` and nothing adapts.
- **Adaptation**: EWMA-smoothed score; additive increase at or below
  `low_threshold`, multiplicative decrease at or above `high_threshold`,
  hold in between — all clamped to the `floor_percent`..`ceiling_percent`
  band around the configured limits. The limiter's effective limits are
  the source of truth: the controller never overwrites an external
  `set_max_*` call with a stale value.
- **Extreme-pressure pause**: at or above `extreme_threshold` for
  `extreme_samples` consecutive samples, admissions pause by flooring the
  limits (concurrency 1, RPM `pause_rpm`); the pause lifts when the score
  drops below `high_threshold`, resuming at the floor band. It deliberately
  does **not** touch `RateLimiter::set_enforced`: `set_enforced(false)` is
  the kill switch that disables enforcement (every later acquire takes the
  shadow path), the opposite of pausing.
- **Control loop**: no thread of its own — every admission and every
  `/stats` scrape triggers a tick (gated by `interval_secs`, non-blocking
  claim, at most one sample at a time), and the due tick runs the sampler
  on the triggering thread, so at most one admission or `/stats` scrape per
  interval can be delayed by up to `sampler_timeout_secs`. This cost exists
  only when the controller is enabled, and an unknown sampler result leaves
  pressure unknown and the controller inert. Best-effort: a missing or hung
  binary yields an unknown sample — never zero pressure, never a startup
  error — and the last good reading is cached and marked stale; with
  neither `adaptive.sampler_bin` nor `OMLX_OS_MONITOR_BIN` set the sampler
  is unavailable (every sample unknown, the controller inert, `/stats`
  reports `sampler_status: "unavailable"` and startup warns). The binary is
  never required at build or test time.

| Key (under `limits.adaptive`) | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | opt-in switch |
| `interval_secs` | `5` | minimum wall time between two control ticks |
| `floor_percent` / `ceiling_percent` | `50` / `150` | adaptation band around the configured limits (at least 1) |
| `ewma_alpha` | `0.3` | EWMA weight of the newest score, `(0.0, 1.0]` |
| `low_threshold` / `high_threshold` / `extreme_threshold` | `0.25` / `0.6` / `0.85` | increase / decrease / pause score thresholds, `[0.0, 1.0]` |
| `extreme_samples` | `3` | consecutive extreme samples that trigger the pause |
| `concurrency_step` | `1` | additive-increase step per tick |
| `concurrency_decrease_factor` | `0.75` | multiplicative-decrease factor, `(0.0, 1.0]` |
| `pause_rpm` | `1` | the small RPM floor the pause sets |
| `sampler_bin` | none | the OS_monitor app the sampler shells out to; `OMLX_OS_MONITOR_BIN` overrides when unset; with neither, the sampler is unavailable and the controller stays inert |
| `sampler_timeout_secs` | `2` | how long one sampler call may block the control loop before it is killed |
| `signal_weights` | `[0.25, 0.2, 0.2, 0.2, 0.1, 0.05]` | the weight of each signal in the score, in gpu, vram, memory, occupancy, queue, throughput order; six non-negative numbers with at least one positive (they need not sum to 1.0 — the score renormalizes over the signals present) |
| `queue_wait_ref_ms` | `5000` | the oldest parked waiter (ms) that maps onto full queue pressure |
| `throughput_ref_tokens_per_s` | `1000` | the completion tokens per second that maps onto full throughput pressure |

Set every tunable under `limits.adaptive` (or `OMLX_LIMITS_JSON`): a
set-but-invalid value on any of the four tunables (`sampler_timeout_secs`,
`signal_weights`, `queue_wait_ref_ms`, `throughput_ref_tokens_per_s`) is
refused at startup with an error naming the key, never silently defaulted;
the pre-existing keys keep the layer's historical style (an out-of-range
value is ignored, the default kept).

**Safe enablement.** Enabling the controller is safe before a sampler exists:
with neither `adaptive.sampler_bin` nor `OMLX_OS_MONITOR_BIN` set, every sample
is unknown, the controller stays inert (startup warns; `/stats` reports
`sampler_status: "unavailable"`) and nothing adapts on no evidence. Adaptation
stays clamped to the `floor_percent`..`ceiling_percent` band (defaults
50%..150%) around the configured limits, extreme pressure floors the limits
rather than disabling enforcement, and `POST /admin/limits/reset` restores the
startup defaults and clears any adaptive override. Read the live effective
limits from `/stats` (`limiter.max_concurrent`,
`adaptive.effective_max_concurrent`) — never the startup config.

#### Raising or lowering an adapter without code changes

Every tunable above is a config key: a "fine adapter" — tighter limits, a
faster or slower controller, different reference points — is a config file
edit, never a rebuild. A minimal example that lowers the concurrency and
RPM caps, enables the controller with a 2 s sampler budget and more
sensitive references, and shrinks the request-body cap:

```json
{
  "base_url": "http://127.0.0.1:8000/v1",
  "api_key_from": "~/.omlx/settings.json#/auth/api_key",
  "model": "<the model id OMLX serves>",
  "limits": {
    "max_concurrent": 8,
    "max_requests_per_minute": 30,
    "adaptive": {
      "enabled": true,
      "sampler_bin": "/path/to/OSMonitorApp",
      "sampler_timeout_secs": 2,
      "queue_wait_ref_ms": 2000,
      "throughput_ref_tokens_per_s": 500
    }
  },
  "serve": {
    "max_body_bytes": 16777216,
    "stats_window": 128
  }
}
```

The same keys ride `OMLX_LIMITS_JSON` / `OMLX_SERVE_JSON` for a per-run
override (the environment wins per field over the file).

### Loop guard

An opt-in loop-detection runtime embedded in the proxy (ODD
loop-guard-component T2, S3/S4/S6): a composition-based sibling of the rate
limiter, backed by the zero-dependency `loop-guard` crate. No new service, no
new binary, no new thread — every evaluation runs on the serving thread,
before the lease. Enabled with `limits.loop_guard.enabled: true` in the config
file or `OMLX_LIMITS_JSON`; **default off — byte-identical behavior without
it** (no signal evaluation, no action, no `loop_guard` section in `/stats`).

On every serving request the proxy builds a `Signal` from data it already has
and evaluates it against the configured policy. It never parses conversation
contents; unknown fields stay unknown, never zero.

- **Signals**: the tool-signature hash — the client-declared
  `X-Omlx-Tool-Signature` header when present, else the request line
  (`METHOD path`) — unless the opt-in declared-signature policy
  (`require_tool_signature`, default off) keeps an unsigned request unknown
  instead, so ordinary unsigned traffic cannot false-repeat; the
  proxy-observed turn counter (every evaluated request)
  and tool counter (requests that carried a declared signature); the
  documented chars/4 body estimate as `tokens_in` (output stays unknown); and
  a caller-injected monotonic timestamp. A bounded history of recent signals
  is what the detectors compare against.
- **Actions** (the first non-Observe verdict in the fixed order
  repeat-signature → burn-rate → no-progress → cycle wins):
  - `Observe` — record only; the request proceeds unchanged.
  - `Inject { prompt }` — the proxied answer carries the additive header
    `X-Omlx-Loop-Guard: inject`. The body is **never rewritten**: the client
    adapter reads the marker and decides how to deliver the break prompt (the
    prompt text itself lives in `limits.loop_guard.inject_prompt`, which the
    adapter reads from the same config chain).
  - `Stop { reason }` — the admission is refused with `409`, the proxy's error
    shape `{"error": {"message": <reason>}}` and the header
    `X-Omlx-Loop-Guard: stop`. No lease is taken and the request never reaches
    the upstream. The guard never fires unless `enabled`.
- **Cycle detector** (opt-in, additive — ODD loop-guard-adapter): the
  `cycle` block selects the structural cycle detector (A-B-A-B and longer
  cycles) appended AFTER no-progress in the evaluation order. Prerequisite
  gating: each detector declares a `min_history` (default 0); the cycle
  detector needs `max_period * min_repetitions - 1` history entries (7 at
  the defaults, 3 with `max_period: 2`), so a gated detector is skipped,
  not called — cycle evaluation starts only once the history can hold the
  configured worst-case pattern.
  Bounds (ODD loop-guard-adapter T5): `max_period` is capped at 32 (the
  crate's `CycleDetector::MAX_PERIOD`), and the prerequisite
  `max_period × min_repetitions − 1` must fit the 64-entry proxy history
  (product at most 65) — a cycle block whose prerequisite cannot fit is
  refused at startup naming the key (otherwise the selected detector would
  be gated out forever while `/stats` listed it active).
- **`/stats`** gains an additive `loop_guard` section when enabled:
  `enabled`, `provider`, `last_action` (`observe` / `inject` / `stop`),
  `last_reason` (the stop reason, `null` otherwise) and `evaluations` —
  plus the additive `detectors` array (the active detector names in
  evaluation order, e.g. `["repeat-signature", "cycle"]`) and `fired` object
  (each active detector's count of non-`Observe` verdicts — every active
  detector present, 0 before any fire; names and counts only, never
  payload content).

| Key (under `limits.loop_guard`) | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | opt-in switch; disabled is byte-identical |
| `provider` | `"omlx"` | the provider key the policy belongs to |
| `inject_prompt` | a short Spanish break prompt | the text every selected detector carries on `Inject` |
| `require_tool_signature` | `false` | opt-in declared-signature policy: an unsigned request stays unknown instead of signing with the request line, so ordinary unsigned traffic cannot false-repeat; declared signatures keep the full contract |
| `repeat_signature.threshold` | `3` | consecutive identical signatures that trigger `Inject` (≥ 2) |
| `repeat_signature.stop_after` | none | consecutive identical signatures that trigger `Stop` (≥ `threshold`) |
| `burn_rate.window_secs` | `60` | the burn-rate window width, in seconds |
| `burn_rate.max_tokens_in` | `100000` | input tokens in the window without a new signature that trigger `Inject` |
| `burn_rate.stop_after` | none | tokens that trigger `Stop` (≥ `max_tokens_in`) |
| `no_progress.max_turn_span` | `50` | turns without a signature change that trigger `Inject` |
| `no_progress.max_tool_span` | `100` | tool calls without a signature change that trigger `Inject` |
| `no_progress.stop_after` | none | span that triggers `Stop` (≥ either span limit) |
| `cycle` | — | a present block selects the additive cycle detector (A-B-A-B and longer cycles), appended after no-progress; absent = not selected |
| `cycle.min_repetitions` | `2` | consecutive repetitions of the cycle that trigger `Inject` (≥ 2; the prerequisite `max_period × min_repetitions − 1` must fit the 64-entry history, product at most 65, else refused) |
| `cycle.max_period` | `4` | the longest cycle period detected (≥ 2, ≤ 32 — the crate's bound; the prerequisite `max_period × min_repetitions − 1` must fit the 64-entry history, product at most 65, else refused) |
| `cycle.stop_after` | none | repetitions that trigger `Stop` (≥ `min_repetitions`) |

A documented opt-in setup — the declared-signature policy on, the
repeat-signature detector selected:

```json
{
  "limits": {
    "loop_guard": {
      "enabled": true,
      "require_tool_signature": true,
      "repeat_signature": { "threshold": 3 }
    }
  }
}
```

With `require_tool_signature` on, an unsigned request is still evaluated and
counted, but its signature stays unknown — the detectors' unknown handling
breaks the run, so unsigned traffic cannot false-repeat.

A detector block that is present selects the detector; an absent one leaves it
out. An enabled guard with no detector block builds an observe-only policy
(pure telemetry — nothing fires).

Set every key under `limits.loop_guard` (or `OMLX_LIMITS_JSON`): a
set-but-invalid value is refused at startup with an error naming the key,
never silently defaulted — and unknown keys are refused too, so a typo'd
detector name cannot silently disable the detector you meant to select. The
cross-field rules (a `stop_after` below its firing threshold, a repeat
threshold below 2) belong to the loop-guard constructors and are refused with
the config key named; an enabled guard is validated up front, so a bad config
never reaches the proxy. A disabled guard is never validated — an inert block
cannot break startup.

**Counters and protection limits.** When enabled, `/stats` carries the
additive `loop_guard` section — `evaluations` counts every evaluated request,
`last_action`/`last_reason` carry the most recent verdict. The protection is
bounded: the guard sees only declared signatures, request lines and
proxy-observed counters — never conversation contents — so it detects
repetition it can observe and nothing else; unknown is never zero; a client
that legitimately repeats one signature past the threshold trips
`Inject`/`Stop` by design, because the detector cannot know intent;
`stop_after` is unset by default, so nothing stops unless stated; and the
break prompt never rides the wire — the client adapter must carry its own
copy.

### Admin control endpoints

An additive, loopback-guarded control surface on the same proxy (ODD
gateway-control-dashboard T2, S7/S10): no new service, no new port, no
credentials — the caller's `Authorization` is never read, and the guard is
the loopback peer itself (`127.0.0.1`/`::1`; the listener binds
`127.0.0.1`, the guard is the explicit backstop). Every endpoint is `POST`,
answers locally — no lease, no upstream, never counted in `requests_total` —
and every response reports the resulting effective state:
`{"ok": true, "limiter": {...}, "adaptive": {...}}` (the `adaptive` section
only when the controller is enabled). The `limiter` object carries the same
field names `/stats` uses, with the limiter's own **effective** limits
(`max_concurrent`, `rpm_limit` — the source of truth after any setter call;
`/stats` reports the same live effective values, so the two surfaces
never diverge),
plus `in_use`, the admission counters (`admitted_total`, `shed_total`,
`timed_out_total`, `shadow_blocked_total`, `wait_nanos_total`,
`oldest_wait_ms`) and `enforced`. With an optional `model` field on the two
limits endpoints (ODD omlx-per-model-limits T2), the `limiter` object reports
the affected configured pool's live state instead — the same fields, read
from that pool's own `Stats` and its in-flight counter — and the default pool
is untouched; an unknown `model` id is a `400` naming it and changes nothing.
The `adaptive` section stays the controller's own state: it governs only the
default pool (S6) and never rewrites a per-model pool.

| Endpoint | Body | Effect |
| --- | --- | --- |
| `POST /admin/limits` | optional `"model": <string>` + `{"max_concurrent": <int ≥ 1>, "max_requests_per_minute": <int ≥ 1 \| null>}` — at least one limit key; `null` RPM disables rate limiting | Sets the effective limits through the adapter's runtime setters, on the default pool (no `model` — today's behavior) or on the configured model pool named by `model`. The adapter's own validation is the gate: zero concurrency and `Some(0)` RPM are refused (`400`, nothing changes), and a rejected pair rolls back whole. An unknown `model` id is a `400` naming it — the pools are config-declared, nothing changes. |
| `POST /admin/limits/reset` | optional `"model": <string>` | Restores the startup defaults from the config `limits` — the model's effective limits for a `model` pool — and clears any adaptive override, default pool only (S6): a default reset resets the controller's pause flags and its next tick adapts from the restored limits; a model reset never touches the controller. |
| `POST /admin/admission/unblock` | optional `{"max_concurrent": <int ≥ 1>}` | "Desatascar la cola": raises the effective concurrency through `set_max_concurrent`, which wakes the parked waiters the new capacity admits. **Not a queue flush** — there is no queue; backpressure is blocking admission. Without a caller-supplied value the target is the configured ceiling: the adaptive band ceiling when the controller is enabled, the configured `max_concurrent` otherwise. |
| `POST /admin/adaptive/pause` | none | Forces the controller's pause floor (concurrency 1, `pause_rpm`) and holds it until an explicit resume. Never calls `set_enforced` — the kill switch *disables* enforcement, the opposite of pausing. `409` when the controller is disabled. |
| `POST /admin/adaptive/resume` | none | Clears the pause so the next control tick recomputes the limits from the live evidence; does not touch the limits itself. `409` when the controller is disabled. |

Non-`POST` methods on an admin path are `405`; an unknown `/admin` path is
`404`; a non-loopback peer is `403`. Errors keep the proxy's error shape
(`{"error": {"message": ...}}`). `/healthz` and `/stats` are unchanged:
read endpoints stay read-only and byte-identical (S9), and no config field
is renamed or removed.

**Pi wiring.** Point Gentle Shell's `omlx` provider at the proxy so every agent
request passes through the limiter: `http://127.0.0.1:8082/v1`.

### Control dashboard (removed)

The native GPUI control dashboard (`dashboard/`, workspace member
`gateway-dashboard`) was **removed from this monorepo by owner decision**:
while the gateway APIs are offered for consumption, the visual surface is
OS_monitor, which already runs locally and can evolve independently — one
less binary to maintain, and no second surface to keep in sync.

The consumption surface is unchanged and stays: `GET /stats` plus the
loopback-guarded `POST /admin/*` endpoints documented above. Any client —
OS_monitor today, another tool tomorrow — polls `/stats` and drives the admin
endpoints over plain HTTP; nothing in the proxy depends on the removed
dashboard, and the admin surface's guarantees (loopback-only, no credentials,
effective-state responses) are exactly what any visual client consumes.

## Context limits

The proxy applies no model-specific context logic: request bodies are forwarded
byte for byte, with no per-model cap, no over-cap refusal and no `max_tokens`
rewrite. The context limit is enforced inside OMLX itself.

## Priority field (reserved)

`omlx-client chat --priority <N>` — an integer in `0-9` (the documented range;
a non-integer or out-of-range value is refused with the flag's name before any
request is built) — adds a `priority` field to the JSON request body sent to
the server. The field is **reserved for a future scheduler** (ODD
gateway-control-dashboard T3, S1/S8): today it is carried through only. The
proxy accepts it and forwards it byte for byte — it never parses the field for
admission, and never reorders, sheds or times requests differently because of
it. With the flag absent the body carries no `priority` field and the request
is byte-identical to one without the option (S9 additivity).

## Configuration

Three layers, first match wins: `OMLX_BASE_URL` / `OMLX_API_KEY` (environment),
then `OMLX_CONFIG` else the config file the installer creates, then
`OMLX_SETTINGS_PATH` else `~/.omlx/settings.json`.

The config file lives outside every repository. `init-config.sh` writes it with
mode `0600` (`--dry-run`, `--force`; `OMLX_CONFIG_DIR` changes the directory) and
fills `model` only if the server answers. When the server answers, it also
templates the per-model limits block (ODD omlx-per-model-limits T3, S2): a
top-level `limits.max_concurrent` mirroring the server's
`scheduler.max_concurrent_requests`, and a `limits.models` entry
(`max_concurrent: 2`, `max_requests_per_minute: 120`) per detected rerank or
embeddings model, so dedicated systems get their own pool from the first
install. With no such model listed — and no positive
`scheduler.max_concurrent_requests` in the server settings — the config stays
byte-identical to a template without the key.

| Key | Meaning |
| --- | --- |
| `base_url` | what to talk to, path prefix included. Plain `http://` is accepted only for a loopback host; any other host needs `OMLX_ALLOW_INSECURE_BASE_URL`, because the key would travel in cleartext. `https://` is refused outright: this client has no TLS stack |
| `api_key_from` / `api_key` | a `<path>#<json-pointer>` or plain file holding the key / a literal key (not recommended, it gets copied around) |
| `model` | default for `chat` |
| `paths` | endpoint names under the base URL: `models` (default `/models`), `chat` (default `/chat/completions`) |
| `limits` | proxy limits: `max_concurrent` (default 16), `max_requests_per_minute` (default none), `max_tokens_per_minute` (default none), `slot_ttl_secs` (default 600), `max_waiters` (default none = unconfigured: the proxy applies a bound of 128 parked waiters — `DEFAULT_MAX_WAITERS` — shedding a caller beyond a full queue; a configured bound, including `0`, passes through untouched), `mode` (`"enforce"` default or `"shadow"`), `enforce_permille` (default 1000, `0..=1000`), `adaptive` (the opt-in adaptive overload controller, default off — see [Adaptive overload control](#adaptive-overload-control)), `models` (per-model limits: a map of model id to the limit keys it overrides — see [Per-model limits](#per-model-limits)) |
| `serve` | proxy settings: `port` (default 8082), `max_connections` (default 256; the concurrent-connection bound — it covers active admissions (`max_concurrent`, default 16), parked waiters (`max_waiters`, default 128) and the admin surface (/healthz, /stats) with headroom; the admission queue bounds what reaches upstream, this bound bounds the thread cost of the connections themselves; `0` opts out to the historical unbounded behaviour; an explicit `null` means unset — the default is kept), `read_timeout_secs` (default 30; the per-read body-read deadline — a client that stalls mid-body is refused `408` within the bound, independently of the header deadline; `0` disables the bound and waits indefinitely), `header_timeout_secs` (default 60; how long a client may take to send its request head before the proxy answers `408` and closes — the head wait only, the body keeps `read_timeout_secs`), and the S4/T4 mechanics keys — `max_body_bytes` (default 67108864 = 64 MiB; a larger request is refused `413`), `log_tail_bytes` (default 32768; the response-stream tail kept for usage extraction), `stats_window` (default 64; the bounded recent `/stats` window), `default_completion_reserve` (default 1024; the completion tokens reserved when a request carries no `max_tokens`), `token_window_secs` (default 60; the sliding token-budget window), `token_poll_ms` (default 25; how often a blocked admission re-checks the window) — plus the S9/S10 admission keys `token_wait_secs` (default 30; how long a blocked token admission may wait for the budget before the deadline admits it unreserved) and `max_inflight_body_bytes` (default 268435456 = 256 MiB; the aggregate in-flight request-body budget across all connections). A set-but-invalid value on any of the eleven strict keys — every key listed above except `port` — is refused at startup with an error naming the key, never silently defaulted; the one exception is an explicit `null` for `max_connections`, the conventional unset marker, which keeps the default. The `retry` block (the 5XX retry/backoff policy) adds `enabled` (default false; retries are opt-in — see the retry section above), `max_retries` (default 2; `0` disables the retry path), `retry_after_cap_secs` (default 30; the cap on an honored upstream `Retry-After`), `backoff_base_ms` (default 250) and `backoff_max_ms` (default 2000) — the capped exponential backoff bounds with full jitter; a set-but-invalid value on any of them is refused the same way, naming the key |

A minimal file for OMLX (which serves everything under `/v1`) needs a base URL,
a key and a model:

```json
{
  "base_url": "http://127.0.0.1:8000/v1",
  "api_key_from": "~/.omlx/settings.json#/auth/api_key",
  "model": "<the model id OMLX serves>"
}
```

| Variable | Read by | Meaning |
| --- | --- | --- |
| `OMLX_BASE_URL`, `OMLX_API_KEY` | binary | overrides, win over every file |
| `OMLX_ALLOW_INSECURE_BASE_URL` | binary | opt-in for plain `http://` on non-loopback hosts; off by default |
| `OMLX_CONFIG` | binary | config file to use |
| `OMLX_SETTINGS_PATH` | binary, `init-config.sh`, `sync-models.sh` | OMLX settings file |
| `OMLX_LIMITS_JSON` | binary (`serve`) | proxy limits, win over the config file's `limits` |
| `OMLX_SERVE_JSON` | binary (`serve`) | proxy settings, win over the config file's `serve` |
| `OMLX_BIN` | `omlx.bash`, `init-config.sh`, `tests/e2e-real.sh` | binary to use |
| `OMLX_CONFIG_DIR` | `init-config.sh` | directory to write the config into |
| `OMLX_INSTALL_PREFIX`, `OMLX_RC_FILE`, `OMLX_GENTLE_DIR` | `install.sh` | prefix, shell rc, Gentle install |
| `OMLX_BUILD_BIN` | `install.sh` | candidate artifact to install and canary |
| `OMLX_CANARY_PORT` | `install.sh` | first canary port tried (default `18811`) |
| `OMLX_SERVE_PORT` | `install.sh` | port the post-deploy check uses (default `serve.port`, else `8082`) |
| `OMLX_VERIFY_ATTEMPTS`, `OMLX_VERIFY_DELAY` | `install.sh` | bounded-attempt budget per check (default 40 attempts, 0.25s apart) |
| `OMLX_PI_MODELS_PATH` | `integrations/pi/sync-models.sh` | file to update |

## Shell extension

`source bash/omlx.bash` adds thin wrappers: `omlx <args…>` (the binary, resolved
as `OMLX_BIN`, then this checkout's `target/{release,debug}`, then `PATH`),
`omlx-models`, `omlx-chat`, `omlx-health` (`omlx models --json`, prints
reachable or not) and `omlx-sync [--dry-run]` (`integrations/pi/sync-models.sh`;
exits 127 when the adapter is absent).

## Integrations

[`integrations/pi/`](integrations/pi/README.md) regenerates only
`providers.omlx` in `~/.gentle-shell/agent/models.json` and installs an
`omlx-docs` subagent that writes documentation on the local model. The binary
knows nothing about Pi; any OpenAI-compatible client can talk to the server
directly, or through the rate-limited proxy at `http://127.0.0.1:8082/v1`.

## Verification

| Layer | Command | Needs |
| --- | --- | --- |
| unit | `cargo test --release` | nothing |
| integration | `bash tests/run.sh` | the release binary; `tests/fake_omlx.py` as upstream; also runs `tests/run-bash.sh` (bash + Pi sync) and `tests/install-canary.sh` (canary upgrade, stubbed) |
| Pi sync only | `bash tests/pi-sync.sh` | nothing |
| end-to-end | `bash tests/e2e-real.sh` | a live server; its last check runs `omlx-client e2e --json`; `--check-config` skips the server, `--no-build`, `--no-sync`, `--prompt TEXT` |
| pre-push | `bash tests/publish-check.sh [--quiet]` | nothing; deny terms from `OMLX_DENY_TERMS` or the default deny-terms file |

`tests/run.sh` isolates `HOME` in a scratch directory outside the repository.

## Limits

- plain `http://` only: `https://` is rejected with an error rather than ignored
- connect timeout 10 s, read timeout 600 s
- `stats` needs the admin endpoints and a key with admin rights; other commands
  work with any key the server accepts
- `chat` prints the answer to stdout; `--stats` and errors go to stderr, so stdout
  stays pipeable
- Rust ≥ 1.74 · bash 3.2 compatible · `python3` for the shell tools

## Credits and license

`omlx-client` grew inside [Gentle Shell](https://github.com/Gentleman-Programming/gentle-shell).
MIT + NO CLAUDE restriction (MITNC-1.0) — see [LICENSE](../../LICENSE.md). The
Jey Code and j.Ai names and logos are brand assets and are not covered by the
MIT grant.
