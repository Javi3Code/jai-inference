# bench — reproducible load benchmarks

`load_bench.py` is a stdlib-only Python harness that drives the
OpenAI-compatible `/v1/chat/completions` surface of the jai-inference
provider endpoints with named concurrency profiles and records latency
percentiles, throughput and error counts by status as a JSON results
document with host facts.

It is the closing follow-up of the 20 Dec 2026 audit absorption
(`odd/tasks/audit-consolidation-4.md`, L7): reproducible load benchmarks
against the real providers.

## Hard constraints (non-negotiable)

1. **The harness only LOADS endpoints that are already running.** It never
   starts a server, never touches launchd, never binds a port — except the
   in-process stub used by `--stub` self-tests. Canonical installs: model
   server `:8000`, omlx proxy `:8082`, nan relay `:8083`. If an endpoint is
   not up (`GET /healthz` ≠ 200), the harness records a `not-measured`
   results file and exits 3; it does not start anything.
2. **Modest load:** max concurrency 8, max duration 60 s per profile
   (`MAX_CONCURRENCY`, `MAX_PROFILE_SECONDS` in `load_bench.py`, enforced at
   parse time and by a per-profile deadline at run time). Requests past the
   deadline are skipped and counted, never sent.
3. **No retries:** the harness measures what the target answers, exactly as
   the target answers it.
4. **No credential handling beyond passthrough:** the only auth it can send
   is an explicit `--header` or `--auth-env VAR` (reads the value from the
   environment at run time). The value is never printed, never written to
   the results file — the JSON records only the source name.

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
```

Results are written to `bench/results/<UTC timestamp>_<profile>_<endpoint>.json`
(one file per profile per endpoint) and a markdown summary is printed.
A `not-measured` file is written when the endpoint's `/healthz` does not
answer 200.

Verify no new listener appeared (the harness must never create one):

```sh
lsof -nP -iTCP -sTCP:LISTEN | grep omlx
```

## Harness self-test (no provider, no credits)

```sh
python3 -m unittest discover -s bench -p 'test_*.py'   # deterministic unit tests
python3 bench/load_bench.py --stub --profile low --model stub-model
```

`--stub` runs the full pipeline against an in-process stub server; its
numbers measure the harness, not a provider.

## Results document

Each JSON file carries: `generated_at`, `profile`, `endpoint`, `health`,
`model`, `prompts`, `max_tokens`, `timeout_s`, `requests_per_level`, `auth`
(source only), `host` (`memsize_bytes`, `free_estimate_bytes` from
`vm_stat`, `git_sha`, python version), and per-level aggregates: `wall_s`,
`attempted`, `completed`, `deadline_skipped`, `transport_errors`,
`status_counts` (exact HTTP statuses), `latency_ms` p50/p95/p99 (nearest
rank, over all answered and transport-failed requests), `throughput_rps`,
`retry_after_seen`, `error_samples`.