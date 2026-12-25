# bench — reproducible load benchmarks

`load_bench.py` is a stdlib-only Python harness that drives the
OpenAI-compatible `/v1/chat/completions` surface of the jai-inference
provider endpoints with named concurrency profiles and records latency
percentiles, throughput and error counts by status as a JSON results
document with host facts.

It is the closing follow-up of the 20 Dec 2026 audit absorption:
reproducible load benchmarks against the real providers.

## Contents

- [Hard constraints (non-negotiable)](#hard-constraints-non-negotiable)
- [Exit statuses](#exit-statuses)
- [Profiles](#profiles)
- [Soak mode](#soak-mode)
- [Reproduce a run](#reproduce-a-run)
- [Harness self-test (no provider, no credits)](#harness-self-test-no-provider-no-credits)
- [Results document](#results-document)

## Hard constraints (non-negotiable)

1. **The harness only LOADS endpoints that are already running.** It never
   starts a server, never touches launchd, never binds a port — except the
   in-process stub used by `--stub` self-tests. Canonical installs: model
   server `:8000`, omlx proxy `:8082`, nan relay `:8083`. If an endpoint is
   not up (`GET /healthz` ≠ 200), the harness records a `not-measured`
   results file — including the health answer's status and a truncated body
   snippet (cut at a 200-byte boundary with a `...` marker whenever content
   was cut, so an operator can tell an endpoint that is up but unhealthy
   from one that is unreachable) — and exits 3; it does not start
   anything.
2. **Modest load:** max concurrency 8, max duration 60 s per profile
   (`MAX_CONCURRENCY`, `MAX_PROFILE_SECONDS` in `load_bench.py`, enforced at
   parse time and by a per-profile deadline at run time). Requests past the
   deadline are skipped and counted, never sent. A request that was already
   in flight when the deadline passed and completed after it is attributed
   to the harness budget, not to the target: it is counted in the level's
   `deadline_overrun` and excluded from the measurement aggregates (the
   per-request timeout is a socket timeout that restarts per socket
   operation, so an in-flight request can still cross the deadline; the
   document must not blame the target for the harness's own budget). See
   [Results document](#results-document). `--requests-per-level` is
   bounded to 1..`MAX_REQUESTS_PER_LEVEL` (1000): the executor queue is
   bounded, because `ThreadPoolExecutor.map` submits every task up front and
   an unbounded value would queue that many callables and futures before the
   deadline gate can drop them. 1000 is 100× the default and far beyond what
   the 60 s budget can complete at any realistic LLM latency, so the cap
   cannot cut off a measurable run. The cap is a hard limit by design —
   there is no CLI override (an override would silently reintroduce the
   unbounded executor queue the cap exists to prevent). The refusal message
   states the cap value and how to change it: edit `MAX_REQUESTS_PER_LEVEL`
   in `load_bench.py` and accept the executor-queue risk.
3. **No retries:** the harness measures what the target answers, exactly as
   the target answers it.
4. **No credential handling beyond passthrough:** the only auth it can send
   is an explicit `--header` or `--auth-env VAR` (reads the value from the
   environment at run time). The value is never printed, never written to
   the results file — the JSON records only the source name. A malformed
   `--header` (missing `:`) is refused by naming only the offending argument
   position; the argument's value is never echoed.

## Exit statuses

| Code | Meaning |
| --- | --- |
| 0 | Measured run completed with at least one completed request, and every results file written. |
| 2 | Argument error (argparse), or output setup/write failure — an unwritable `--out-dir`, or a results file that could not be written. Each level's aggregate is written atomically as it completes (serialize the full document → temp file in the same directory → fsync → rename → fsync the directory), so a failed write preserves the previous on-disk content and a later write failure does not lose the levels already recorded. The directory fsync runs after the rename, outside the temp-cleanup scope: if it fails (e.g. `EINVAL` on a filesystem without directory fsync) the file is already on disk, so the run prints a durability warning on stderr (written, but directory sync failed) instead of reporting a write failure — the exit-code contract for real write failures is unchanged. On a write failure the run stops immediately: no success-shaped summary is printed for a file that was not written, and the remaining profiles are not run. A write failure that is not an `OSError` (e.g. a serialization bug) is classified in the error message with its exception type and stops the run the same way — reported, never silently swallowed; control-flow exceptions (`KeyboardInterrupt`, `SystemExit`) are never caught. |
| 3 | Endpoint not measured: `GET /healthz` did not answer 200. A `not-measured` file is recorded (with the health status and a truncated body snippet) and nothing is started. |
| 4 | Measured run completed but every request failed: zero completed requests across all profiles (all 5xx, all timeouts, or every request deadline-skipped). Automation can distinguish a total-failure run from a clean one. |

## Profiles

| Profile | Concurrency levels |
| --- | --- |
| `low` | 1, 2 |
| `mid` | 4 |
| `high` | 8 |
| `all` | low + mid + high |

Each level runs `--requests-per-level` requests (default 10) with a fixed
small prompt set cycled round-robin (`PROMPTS` in `load_bench.py`). All
levels of one profile share the 60 s deadline.

## Soak mode

`--soak --soak-minutes N` runs a prolonged stability test: continuous
low-concurrency load for an operator-chosen duration, split into fixed
windows. `N` is a positive integer hard-capped at 720 minutes (12 h,
`SOAK_MAX_MINUTES` in `load_bench.py`); anything outside 1..720, a missing
`--soak-minutes`, or `--soak-minutes` without `--soak` is an argument
error (exit 2). `--soak` is incompatible with `--profile` (exit 2): soak
ignores profile levels and runs its own continuous load at concurrency 1
(`SOAK_CONCURRENCY`, within the 1–2 low-concurrency band). The 60 s
per-profile cap applies to load profiles only; the soak duration is its own
bounded knob.

The soak is split into 60 s windows (`SOAK_WINDOW_SECONDS`). Each window
records an aggregate with the same shape as a level aggregate (plus a
`window` index and `error_rate`, the share of known-outcome requests —
completed answers plus transport errors — that were non-2xx answers or
transport errors; deadline overruns are excluded from the denominator and
recorded separately, since their outcomes are discarded): p50/p95/p99
latency, `response_rps` and `successful_rps`, `completed`,
`status_counts`, and the same deadline accounting
(`deadline_skipped`/`deadline_overrun`). Windows are written atomically as
they complete, like levels; each completed window rewrites the full
document, which is the cost of per-window crash resilience over long soaks
— a deliberate trade-off, not an accident.

The results document also carries a degradation trend in `doc["soak"]`
(`minutes`, `duration_s`, `window_seconds`, `concurrency`,
`degradation_trend`, `trend_reasons`), computed by a simple documented
heuristic (`compute_degradation_trend`): the flag is true when the last
window's p95 latency is strictly greater than 2× the first window's p95,
or the last window's error rate is strictly higher than the first window's
(comparing first vs last only — a transient mid-soak spike that recovers
does not flag). Fewer than two windows never flag a trend; `trend_reasons`
explains the verdict either way.

Soak runs follow the same exit-status contract: 0 when at least one
request completed, 4 when every request failed, 2 on argument or write
failure, 3 when the endpoint is not measured.

## Reproduce a run

From the repository root:

```sh
# omlx proxy (injects the upstream credential itself; no caller key needed)
python3 bench/load_bench.py --endpoint http://127.0.0.1:8082 \
    --profile low --profile mid --model qwen4

# nan relay (the caller's Authorization header is the upstream credential)
NAN_API_KEY="$(security find-generic-password -s NAN_KEY -w)" \
python3 bench/load_bench.py --endpoint http://127.0.0.1:8083 \
    --profile low --profile mid --model glm5.3-flash \
    --auth-env NAN_API_KEY

# soak: 2 h of continuous low-concurrency load against the omlx proxy
python3 bench/load_bench.py --endpoint http://127.0.0.1:8082 \
    --soak --soak-minutes 120 --model qwen4
```

Results are written to `bench/results/<UTC timestamp>_<profile>_<endpoint>_<unique suffix>.json`
(one file per profile per endpoint) and a markdown summary is printed. The
endpoint segment is the endpoint URL with both `http://` and `https://`
schemes stripped, `:` and `/` replaced by `_`. The unique suffix (8 hex
chars) makes every filename unique per run, so two runs of the same profile
and endpoint inside one second never overwrite each other; the `not-measured`
file carries the same suffix. Each level's aggregate is written into the file
atomically as it completes (serialize → temp file → fsync → rename → fsync
the directory, so the document survives a host crash), so a write
failure partway through a profile keeps the levels already recorded, and the
run stops at the first write failure instead of printing a success-shaped
summary for an unwritten file. The directory fsync runs after the rename,
outside the temp-cleanup scope: if it fails (e.g. `EINVAL` on a filesystem
without directory fsync) the file is already on disk, so the run prints a
durability warning on stderr — written, but directory sync failed — instead
of reporting a write failure; the exit-code contract for real write failures
is unchanged. Temp files are tracked and swept at
interpreter exit, so they do not leak on normal or exception paths; the
residual window is uncatchable termination (SIGKILL, default SIGTERM, power
loss), which never runs the exit sweep and can still leave a dot-prefixed
`.load_bench_tmp_*.json` in the results directory — harmless: it is never a
results document and nothing reads it back. A `not-measured` file is written
when the endpoint's `/healthz` does not answer 200; it records the health
status and a truncated body snippet (see Exit statuses).

Verify no new listener appeared (the harness must never create one):

```sh
lsof -nP -iTCP -sTCP:LISTEN | grep omlx
```

## Harness self-test (no provider, no credits)

```sh
python3 -m unittest discover -s bench -p 'test_*.py'   # deterministic unit tests
python3 bench/load_bench.py --stub --profile low --model stub-model
python3 bench/load_bench.py --stub --soak --soak-minutes 1 --model stub-model \
    --out-dir "$(mktemp -d)"   # soak smoke against the in-process stub
```

Without `--out-dir` a `--stub` run writes its artifact into `bench/results/`
like any other run; pass `--out-dir <tmp>` to keep self-test artifacts out of
the tracked results directory.

`--stub` runs the full pipeline against an in-process stub server; its
numbers measure the harness, not a provider. Every document a `--stub` run
emits carries `"provenance": "stub-self-test"` (live runs carry
`"live-endpoint"`), on every write path — measured and `not-measured` alike
— so a self-test artifact is always distinguishable from a real measurement
in the recorded JSON, even when `measured` is true. The test
stub also implements a `fail_after` hook (a monotonic deadline after which it
answers 500 instead of 200) so the unit tests can drive non-200 answers
through `run_level`.

## Results document

Each JSON file carries: `generated_at`, `profile`, `endpoint`, `provenance`
(`live-endpoint` | `stub-self-test`), `health`,
`model`, `prompts`, `max_tokens`, `timeout_s`, `requests_per_level`, `auth`
(source only), `host` (`memsize_bytes`, `free_estimate_bytes` from
`vm_stat`, `git_sha`, python version — sampled once per run at run start,
since the run is one measurement event against one host state; recorded per
field: a probe that fails leaves that field `null` and keeps the rest usable;
no host-facts probe or `vm_stat` variant can abort the run), `totals` (level
count and summed
`completed`/`attempted`/`deadline_skipped`/`deadline_overrun`/
`transport_errors`, derived from the levels and recomputed on every write so
it never lags the recorded levels), and per-level aggregates:
`wall_s`, `attempted`, `completed`, `deadline_skipped` (requests never sent
because the deadline had passed), `deadline_overrun` (requests that were in
flight at the deadline and completed after it — attributed to the harness
budget, excluded from the measurement aggregates), `transport_errors`,
`status_counts` (exact HTTP statuses), `latency_ms` p50/p95/p99 (nearest
rank, over all answered and transport-failed requests), `response_rps`
(all answered responses per second, including 429/5xx — the rate of
responses, not of useful work), `successful_rps` (2xx responses only per
second), `retry_after_seen`, `error_samples`.

A soak run (`--soak`) uses the same document shape with `profile: "soak"`:
`levels` holds one window aggregate per 60 s window (level-shaped, plus
`window` and `error_rate`), `totals` sums the windows, and a `soak` block
carries the run parameters and the degradation trend verdict
(`degradation_trend`, `trend_reasons` — see [Soak mode](#soak-mode)).