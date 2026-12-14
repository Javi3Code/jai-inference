<p align="center">
  <img src="assets/jeycode.png" width="112" alt="Jey Code">
</p>

<h1 align="center">omlx_provider</h1>

<p align="center">
What the OMLX CLI does not do: prompt from the terminal with real reasoning control,<br>
see the numbers, keep an agent's provider list in sync, and rate-limit what reaches the server.<br>
One binary · `serde_json` + the jai rate limiter adapter · no runtime<br>
<sub>A <strong>j.Ai</strong> project</sub>
</p>

```bash
cargo build --release     # -> target/release/omlx-client
bash bash/install.sh      # PATH + shell commands + machine config
omlx-client doctor        # is everything wired?
```

## What it is

`omlx-client` talks directly to the OMLX server's OpenAI-compatible API, at the
host and port the server itself listens on, on its `/v1` path. It augments
`omlx start|serve|launch` — it does not replace it. On top of that, `serve`
opens a port of its own: a minimal rate-limited forwarding proxy (ADR 0002).
The binary is named `omlx-client` so it never shadows `omlx` on `PATH`.

It adds what the server CLI leaves out: `chat`, per-request reasoning and sampling
control, a usage summary, and a sync for Pi's provider list.

## Canonical endpoint: one model server per host

Every client here talks to ONE model server: the native, launchd-supervised job
`sh.brew.omlx` (`/opt/homebrew/opt/omlx/bin/omlx serve`, `OMLX_SUPERVISED=launchd`)
on `http://127.0.0.1:8000` — the endpoint `~/ai_suite/configs/omlx/env.json`
declares as `base_url`, and the canonical endpoint for this binary too
(`http://127.0.0.1:8000/v1` with OMLX's defaults).

- Never start a second `omlx serve` / `omlx-server`: not on another port, not
  for one task, not with a `model_dir` override. A second instance shares the
  same `~/.omlx` (settings, model registry, SSD cache directory) and splits
  unified memory against the first.
- `omlx-client serve` on `:8082` is a loopback forwarder to `:8000`, not a
  second server: it stays allowed and loads no models.
- `server.port` in `~/.omlx/settings.json` stays `8000`.
- Verify with `lsof -nP -iTCP -sTCP:LISTEN | grep omlx` (one model server on
  `:8000`) and `GET /admin/api/stats` — the API, never the dashboard, whose
  page can keep showing the ceilings from when a duplicate was alive
  (ADR 0003).

## Install

| Step | Command |
| --- | --- |
| build only | `cargo build --release` → `target/release/omlx-client` |
| install | `bash bash/install.sh` |
| machine config | `bash bash/init-config.sh` (also run by `install.sh` when no config exists) |

`install.sh` builds with `cargo build --release` when the release binary is not
there yet, installs the binary, appends a sourced block to your shell rc,
creates the config if missing, and installs the `omlx-docs` subagent when a
Gentle install is present. It is idempotent.

An upgrade is the same command, and it proves itself before it replaces
anything:

1. **Preflight** — a candidate artifact that is missing or not executable ends
the run non-zero before `$PREFIX/omlx-client` is touched. A redeploy that
removes the artifact can no longer leave the proxy down with ECONNREFUSED.
2. **Canary** — the candidate listens on a disposable port (the first free one
   from `OMLX_CANARY_PORT`, `18811` by default; never `8000`, never `8082`) and
   must answer `GET /healthz` and `GET /v1/models` with a 2xx before it is
   stopped. No model is loaded and the live agent keeps running.
3. **Replace** — the candidate is written beside the served binary and renamed
   onto it: a new vnode, never a copy over the binary the running agent maps
   (that leaves the old signature attached and launchd refuses the job with
   `OS_REASON_CODESIGNING`). The previous binary is kept as
   `$PREFIX/.omlx-client.previous` for the rollback.
4. **Verify** — the agent restarts with `launchctl bootout` + `bootstrap` (never
   `kickstart`, which reuses the cached signature) and `GET /healthz` on the
   served port (`serve.port` in the client config) must answer within bounded
   attempts (`OMLX_VERIFY_ATTEMPTS`, default 40).
5. **Roll back** — if it does not answer, the previous binary goes back through
   the same rename, the agent restarts again, the restored service is verified,
   and the run exits non-zero naming the rollback. A failed upgrade never leaves
   the proxy down.

| Flag | Effect |
| --- | --- |
| `--dry-run` | print the whole plan, including the canary and the rollback, change nothing |
| `--no-build` | skip `cargo build --release` |
| `--no-canary` | skip step 2 only, say so; preflight, replace and verify still run |
| `--uninstall` | remove the binary, the rc block, the subagent and its routing key |
| `--prefix DIR` | install prefix (default `~/.local/bin`) |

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
| `omlx-client serve [--port N] [--request-log PATH]` | the minimal rate-limited forwarding proxy (port 8082 by default) |
| `omlx-client --version` / `--help` | version / usage |

Every subcommand takes `-h`/`--help`. Exit code is `0` on success and `1` on any
error — `e2e` is the exception: it has its own exit-code contract (see below).

### chat

Prompt: words are joined with spaces; with no words it reads stdin; a bare `-`
reads stdin explicitly.

| Flag | Meaning |
| --- | --- |
| `-m`, `--model <ID>` | model to use (default: config, else the first the server serves) |
| `-s`, `--system <TEXT>` | system prompt |
| `--system-file <PATH>` | read the system prompt from a file |
| `--reasoning-effort <S>` | sent as `reasoning_effort` |
| `--thinking-budget <N>` | sent as `thinking_budget` |
| `--no-thinking` | `enable_thinking: false` for this request |
| `--max-tokens <N>`, `--temperature <F>`, `--top-p <F>`, `--top-k <N>`, `--seed <N>` | sampling, passed through to the server |
| `--stop <TEXT>` | stop sequence, repeatable |
| `--no-stream` | wait for the whole answer |
| `--json` | raw upstream JSON (implies `--no-stream`) |
| `--envelope` | one JSON object `{model, text, usage}` (implies `--no-stream`) |
| `--stats` | token usage and speed on stderr |

```bash
omlx-client chat "quick answer, no deliberation" --no-thinking
omlx-client chat --reasoning-effort high --thinking-budget 512 "think this through"
omlx-client chat --max-tokens 200 --temperature 0.2 --top-p 0.9 --seed 7 --stop END "deterministic-ish"
omlx-client chat --stats "count to three"
# omlx-client: 14 prompt + 8 output (0 reasoning) · 7 cached (50%) · 169.2 tok/s · ttft 0.07s
```

`--stats` also asks the server for usage on streamed answers; when the server
reports none, it says so on stderr.

Capped models (see [Context caps](#context-caps)) are enforced here too: a
prompt whose estimate exceeds the cap fails before the request is sent, and
`--max-tokens` is clamped to the remaining context.

### models

| Flag | Meaning |
| --- | --- |
| `--status` | read-only residency and device status: `GET /models/status` under the API prefix plus `GET /admin/api/device-info` at the server root |
| `--json` | JSON array; with `--status` one merged object: `device`, `model_count`, `loaded_count`, `final_ceiling`, `current_model_memory`, and `models` (per model, only these keys: `id`, `loaded`, `is_loading`, `pinned`, `estimated_size`, `resident_estimated_size`, `actual_size`) |

The table shows `ID`, `TYPE` (`model_type`), `CONTEXT` (`max_model_len`, capped —
see [Context caps](#context-caps)). Without
`--status`, `models` behaves exactly as before.

`models --status` is tokenmonitor's "Models alive" source: strictly read-only —
load, unload and pin stay `omlx`'s job, there is no second control surface here.
An older server without these endpoints (404) fails with a hint: it needs a
recent OMLX (0.8+) and a key with admin rights.

### stats

Reads `/admin/api/stats`, and `/admin/api/usage` with `--usage`.

| Flag | Meaning |
| --- | --- |
| `--usage` | include the time-windowed usage summary |
| `--range <RANGE>` | `today`, `yesterday`, `7d`, `30d`, `90d`, `month` — implies `--usage` |
| `--model <ID>` | restrict the usage summary to one model — implies `--usage` |
| `--json` | `{"stats": …, "usage": …}` |

Usage details (prompt_tokens, completion_tokens, etc.) ride `--usage` — the client always sends `include_details=true` to the server. The server only supports fixed ranges (today, yesterday, 7d, 30d, 90d, month); arbitrary windows via `--since`/`--until` are not available. Anything outside that range list is rejected before the request. The admin endpoints live at the server root, need OMLX 0.8+ and a key with admin rights.

### config

Prints the resolved config file, base URL and where it came from, whether a key is
present and from where, the default model and the endpoint names. The key itself
is only printed with `--show-key`.

### setup

Writes the `model` key of an existing config file and nothing else: base URL and
key keep coming from wherever they already came from. Requires a reachable server.

| Flag | Meaning |
| --- | --- |
| `--model <ID>` | set this model; must be one the server serves |
| `--yes` | take the first served model, no prompt |
| `--dry-run` | print what would be written, change nothing |

Without a terminal it fails instead of hanging, so pass `--model` or `--yes`.

### doctor

Checks, in order: config resolves, a key is available, the server answers, the
default model is served, each endpoint name answers, the serve proxy answers
(only when the config file names a `serve.port`), Pi's `models.json` matches
what is served. Each line is `ok`, `warn` or `FAIL` plus a `next:`
action; `--json` returns `{"ok": bool, "checks": [{name, status, detail, next}]}`.
Warnings do not fail the run. It never mutates anything.

### e2e

The reusable probe harness: one command that proves the local OMLX works, so no
project needs to improvise a server of its own. It is strictly read-only — it
never starts, stops or reloads a server, never loads or unloads a model, and
never prints the key.

```bash
omlx-client e2e                          # profile quick, one line per probe
omlx-client e2e --profile full           # adds stream, tools, admission
omlx-client e2e --json | jq -e .ok       # gate a session or a job on it
omlx-client e2e --json --require-server  # "no server" is a failure, not a note
```

| Flag | Meaning |
| --- | --- |
| `--profile quick\|full` | which probes run; `quick` is the default |
| `--model <ID>` | the model the probes must exercise (default: the config, then the first id the server serves) |
| `--admission-tokens <N>` | size of the admission prompt in tokens, default `8000`, calibrated through `/tokenize` |
| `--json` | one result object on stdout — `{ok, server, exit_code, probes}` — with the human summary on stderr |
| `--require-server` | report "no server" as exit `1` instead of the informational exit `2` |

Each probe reports `pass`, `fail` or `skip` plus a one-line reason:

| Probe | Profile | It asserts |
| --- | --- | --- |
| `health` | quick | the server answers, reports a version, has at least one model loaded and memory pressure is exactly `ok` |
| `models` | quick | the model list includes the configured id, or the alias it is served under |
| `chat` | quick | one non-streaming completion: non-null content and a usage block with `prompt_tokens` and `completion_tokens` |
| `stream` | full | a content delta before the terminal usage block, and that block |
| `tools` | full | `finish_reason: tool_calls` with a structured call and well-formed JSON arguments |
| `admission` | full | a prompt of `--admission-tokens` tokens is accepted (HTTP 200), reporting TTFT and reused tokens; a `400` from the prefill memory guard is a failure that quotes the guard's numbers |
| `embeddings`, `vision`, `audio` | always | `skip`, naming the registered model that would serve the capability; the harness never loads one to find out |

Loaded-model count is reported, never a failure on its own: a primary beside
embeddings or audio is normal. The capability probes are the other honest
`skip`: they can never fail a run.

| Exit | Meaning |
| --- | --- |
| `0` | every probe passed or skipped |
| `1` | a probe failed, the configuration did not resolve, or no server was found while `--require-server` was passed |
| `2` | no server listening: nothing to test yet (`--require-server` upgrades it to `1`) |
| `3` | more than one `omlx-server` process, naming each pid and port; no flag can suppress it |

`tests/e2e-real.sh` calls this command as one of its own checks.

### serve

A minimal forwarding proxy in front of the OMLX server: forwarding + limits +
`/healthz` + `/stats`, nothing else (ADR 0002). Session watching and compaction
stay removed.

```bash
omlx-client serve                 # listens on 127.0.0.1:8082 (config serve.port)
omlx-client serve --port 9090     # CLI flag beats the config
omlx-client serve --request-log requests.jsonl   # one JSON line per forwarded request
```

| Aspect | Behaviour |
| --- | --- |
| Port | `--port` > `serve.port` in the config chain > `8082`; the client uses the same path prefix as the upstream base URL |
| Forwarding | every request goes to the configured base URL with this binary's own credentials — the client's key never reaches the upstream; responses stream byte for byte, SSE cadence preserved |
| Cache | request bodies are forwarded byte for byte and history is never rewritten, so the OMLX server's prefix cache stays intact — the one exception is the context cap clamp (see [Context caps](#context-caps)), which rewrites only `max_tokens` of a capped model's request |
| Request log | `--request-log PATH` appends one JSON line per forwarded request (`ts`, `model`, `status`, `wait_time_ms`, and `prompt_tokens`/`completion_tokens` when the upstream usage block is parseable); bodies, headers and credentials are never logged, and a failed append warns once on stderr without breaking serving |
| Limits | concurrency/RPM via `jai-inference-rate-limiter-adapter`, plus optional token-aware admission (`max_tokens_per_minute`); beyond a limit a request **blocks** (backpressure), it does not fail |
| Connection bound | `serve.max_connections` (config file or `OMLX_SERVE_JSON`, default **unset**) caps the concurrent connections the proxy accepts: beyond it a connection is answered `503` in the proxy's existing overload shape instead of spawning another thread; unset keeps the unbounded one-thread-per-connection behaviour |
| Token admission | with `max_tokens_per_minute` set, every request reserves an estimate — body chars/4 plus the request's `max_tokens` (a documented 1024 fallback when absent) — against a sliding one-minute budget **before** taking a concurrency lease, and blocks (backpressure) until the budget fits; the queue-wait header includes this wait. On completion it settles the real charge: reserve minus actual completion tokens when the upstream usage block is parseable, else the same heuristic over the response body; a client disconnect or unparseable usage settles with that heuristic over the bytes received (a partial stream charges what was delivered, never the whole reserve), and a request that never reached the upstream refunds its full reserve. An estimate that could never fit the whole window is forwarded unreserved rather than blocked forever. The chars/4 estimate is approximate by design — a floor for admission, not a billing number |
| Backpressure headers | every response that reached the limiter carries `X-Omlx-Queue-Wait-Ms` (milliseconds the request blocked in admission — token budget, then lease; `0` when it did not queue — the same value the request log records) and `X-Omlx-Limiter-In-Use` (`in_use/max_concurrent`), so an agent can tell "queued behind you" from "server slow" and adapt (back off, reorder) instead of timing out blindly. `/healthz` and `/stats` keep their shapes and carry no such headers |
| `/healthz` | answers locally, unthrottled, without touching the upstream or acquiring a slot |
| `/stats` | answers locally, unthrottled and without a slot: `requests_served`, `errors`, a bounded recent window (`count`, `avg_ttft_ms`, `min_ttft_ms`, `avg_tok_s` over the last 64 forwarded requests), the limiter snapshot (`in_use`/`max_concurrent`) and the token reservation (`reserved`/`max_tokens_per_minute`, the latter `null` when token admission is disabled). TTFT is milliseconds from the request fully read to the first upstream response body byte; tok/s uses the upstream usage block when present, else an approximate ~4-bytes-per-token heuristic over the response body (a single-chunk answer reports no rate). Bodies, headers and credentials are never exposed |
| 503 | for degenerate config (e.g. `max_concurrent: 0`) or when the connection bound (`serve.max_connections`) is exceeded; upstream failures are 502 |
| Context caps | qwen4 requests are refused with `400` before the lease and the upstream when the prompt estimate exceeds the cap, and `max_tokens` past the remaining context is clamped (see [Context caps](#context-caps)) |

Limits layer, first match wins per field: `OMLX_LIMITS_JSON` > the `limits`
object in the config file > defaults (`max_concurrent: 16`, no RPM cap, no
token cap, `slot_ttl: 600s` = the read timeout, so a live generation is never
reclaimed as a zombie). The connection bound (`serve.max_connections`) is the
one setting that refuses instead of blocking, and only when it is set.

**Host operating constraint.** Heavy checks must not run while a large model
is resident on this host: `omlx-client e2e --profile full` (its admission
probe), benchmarks and load tests compete with the resident model for the
same unified memory and can evict or stall it. Run them only when the model
is unloaded.

The rate limiter is the `rate-limiter-adapter` crate (MIT), consumed as an
external path dependency from the monorepo's sibling `rate-limiter-adapter/`
checkout (`../../rate-limiter-adapter`); it is not vendored — that crate is
the single source of truth.

```json
{
  "limits": {"max_concurrent": 16, "max_requests_per_minute": 60, "max_tokens_per_minute": 120000, "slot_ttl_secs": 600},
  "serve": {"port": 8082, "max_connections": 64}
}
```

| Variable | Meaning |
| --- | --- |
| `OMLX_LIMITS_JSON` | the limits object itself, e.g. `{"max_concurrent": 4}` (the nested `{"limits": {...}}` shape is accepted too) |
| `OMLX_SERVE_JSON` | the serve object itself, e.g. `{"port": 9090, "max_connections": 64}` |

**Pi wiring.** Point Gentle Shell's `omlx` provider at the proxy so every
agent request passes through the limiter: `http://127.0.0.1:8082/v1`.
`doctor` probes the proxy only when the config file explicitly names a
`serve.port`; a dead proxy port warns, it never fails the run.

## For scripts and agents

```bash
printf '%s' "$STACK_TRACE" | omlx-client chat --system-file prompt.md   # prompt from stdin
omlx-client chat --envelope "summarise this" | jq -r .text              # one JSON object out
omlx-client doctor --json | jq -e .ok                                  # gate a session on it
omlx-client setup --model my-model --yes                              # write the default once
```

## Configuration

Three layers, first match wins:

| Layer | Source |
| --- | --- |
| 1 | `OMLX_BASE_URL`, `OMLX_API_KEY` |
| 2 | `OMLX_CONFIG`, else `~/ai_suite/configs/omlx/env.json` |
| 3 | `OMLX_SETTINGS_PATH`, else `~/.omlx/settings.json` |

The machine-local file lives outside every repository. `init-config.sh` writes it
with mode `0600` (`--dry-run`, `--force`; `OMLX_CONFIG_DIR` changes the
directory) and fills `model` only if the server answers.

**One port, one path — plus the proxy.** The client talks directly to the OMLX
server at the host and port the server itself listens on — `server.host` and
`server.port` from `~/.omlx/settings.json`, or whatever `OMLX_BASE_URL` /
the config file's `base_url` names first — and on the server's `/v1` path.
`serve` additionally opens `127.0.0.1:8082` (configurable) as a rate-limited
forwarding proxy; clients that do not need the limits keep pointing at the
server directly: `http://127.0.0.1:8000/v1` with the values OMLX ships with.

| Key | Meaning |
| --- | --- |
| `base_url` | what to talk to, path prefix included. Plain `http://` is accepted only for a loopback host (`localhost`, `127.0.0.0/8`, `::1`); any other host needs the explicit `OMLX_ALLOW_INSECURE_BASE_URL` opt-in, because the API key would travel in cleartext. `https://` is refused outright: this client has no TLS stack, so a remote non-loopback host is reachable only over plain `http://` — cleartext, key included |
| `api_key_from` | `<path>#<json-pointer>`, or a plain file holding the key |
| `api_key` | literal key — not recommended, it gets copied around |
| `model` | default for `chat` |
| `paths` | endpoint names under the base URL: `models` (default `/models`), `chat` (default `/chat/completions`) |
| `limits` | proxy limits: `max_concurrent` (default 16), `max_requests_per_minute` (default none), `max_tokens_per_minute` (default none; token-aware admission, reserve/settle), `slot_ttl_secs` (default 600) |
| `serve` | proxy settings: `port` (default 8082), `max_connections` (default none — unbounded; beyond the limit a connection is answered 503 in the overload shape instead of spawning a thread), `read_timeout_secs` (default none: wait indefinitely; `0` disables the bound) |

OMLX serves everything under `/v1` and nowhere else (`/openai/v2` and `/models`
answer 404), so a config file for it only needs a base URL, a key and a model:

```json
{
  "base_url": "http://127.0.0.1:8000/v1",
  "api_key_from": "~/.omlx/settings.json#/auth/api_key",
  "model": "<the model id OMLX serves>"
}
```

Plain JSON: read it with `jq`, `yq` or `python3`.

| Variable | Read by | Meaning |
| --- | --- | --- |
| `OMLX_BASE_URL`, `OMLX_API_KEY` | binary | overrides, win over every file |
| `OMLX_ALLOW_INSECURE_BASE_URL` | binary | explicit opt-in for plain `http://` base URLs on non-loopback hosts (sends the API key in cleartext); off by default |
| `OMLX_CONFIG` | binary | config file to use |
| `OMLX_SETTINGS_PATH` | binary, `init-config.sh`, `sync-models.sh` | OMLX settings file |
| `OMLX_LIMITS_JSON` | binary (`serve`) | proxy limits, win over the config file's `limits` |
| `OMLX_SERVE_JSON` | binary (`serve`) | proxy settings (`port`, `max_connections`, `read_timeout_secs`), win over the config file's `serve` |
| `OMLX_BIN` | `omlx.bash`, `init-config.sh`, `tests/e2e-real.sh` | binary to use |
| `OMLX_CONFIG_DIR` | `init-config.sh` | directory to write the config into |
| `OMLX_INSTALL_PREFIX`, `OMLX_RC_FILE`, `OMLX_GENTLE_DIR` | `install.sh` | prefix, shell rc, Gentle install |
| `OMLX_BUILD_BIN` | `install.sh` | candidate artifact to install and canary (default: the release build under the checkout) |
| `OMLX_CANARY_PORT` | `install.sh` | first canary port tried (default `18811`; never `8000` or `8082`) |
| `OMLX_SERVE_PORT` | `install.sh` | port the post-deploy check uses (default: `serve.port` from the client config, else `8082`) |
| `OMLX_VERIFY_ATTEMPTS`, `OMLX_VERIFY_DELAY` | `install.sh` | bounded-attempt budget per check (default 40 attempts, 0.25s apart) |
| `OMLX_PI_MODELS_PATH` | `integrations/pi/sync-models.sh` | file to update |

## Shell extension

`source bash/omlx.bash` adds thin wrappers, one per job:

| Function | Delegates to |
| --- | --- |
| `omlx <args…>` | the binary, resolved as `OMLX_BIN`, then this checkout's `target/{release,debug}`, then `PATH` |
| `omlx-models [args…]` | `omlx-client models` |
| `omlx-chat [args…]` | `omlx-client chat` |
| `omlx-health` | `omlx-client models --json`, prints reachable or not |
| `omlx-sync [--dry-run]` | `integrations/pi/sync-models.sh`; exits 127 when the adapter is absent |

## Integrations

| Directory | Client | What it does |
| --- | --- | --- |
| [`integrations/pi/`](integrations/pi/) | Pi / Gentle | regenerates only `providers.omlx` in `~/.gentle-shell/agent/models.json`, and installs an `omlx-docs` subagent that writes documentation on the local model |

The binary itself knows nothing about Pi; any OpenAI-compatible client — Pi
included — can talk to the OMLX server directly at its own base URL
(`http://127.0.0.1:8000/v1` with OMLX's defaults), or through the rate-limited
proxy at `http://127.0.0.1:8082/v1` when concurrency/RPM limiting is wanted.
See
[`integrations/pi/README.md`](integrations/pi/README.md)
for the guarantees of the sync and the limits of thinking levels on OMLX.

## Verification

| Layer | Command | Needs |
| --- | --- | --- |
| unit | `cargo test --release` | nothing (154 unit + 1 `serve` proxy integration) |
| integration | `bash tests/run.sh` | the release binary built (`cargo build --release`); `tests/fake_omlx.py` as upstream (64 checks) |
| bash + Pi sync | run by `tests/run.sh` through `bash tests/run-bash.sh` | nothing |
| canary upgrade | run by `tests/run.sh` through `bash tests/install-canary.sh` | nothing; stub `curl`/`launchctl`/artifact, no server, no network |
| end-to-end | `bash tests/e2e-real.sh` | a live server; its last check runs `omlx-client e2e --json`; `--check-config` skips the server, `--no-build`, `--no-sync`, `--prompt TEXT` |
| pre-push | `bash tests/publish-check.sh [--quiet]` | nothing; deny terms from `~/ai_suite/configs/publish/deny-terms.txt` or `OMLX_DENY_TERMS` |

`tests/run.sh` isolates `HOME` in a scratch directory outside the repository, so
it never reads your real config.

## Context caps

The local qwen4 model advertises a larger window on the server than the
workspace runs it at: **300,000 tokens**. The cap is a module constant
(`QWEN4_CONTEXT_CAP` in `src/context_cap.rs`) applied uniformly on all three
surfaces, matched case-insensitively by a `qwen4` substring in the model id
(the live catalog's only match is the model served as `qwen4`):

- **models listing**: the table's `CONTEXT` column shows the effective
  (capped) context and a note names the cap; `--json` keeps each entry's own
  `max_model_len` as the server reported it and adds a `context_cap` field to
  each capped model so clients can respect it.
- **proxy (`serve`)**: a request for a capped model whose prompt estimate
  exceeds the cap is refused with `400` before the lease and the upstream,
  with an error naming the model, the cap and the estimate. A request
  carrying `max_tokens` past the remaining context (cap minus prompt
  estimate) is forwarded with `max_tokens` clamped to the remaining context,
  never below 1 — the one body rewrite the proxy makes, reserved for capped
  models.
- **chat client**: same rule — an over-cap prompt fails with the same error
  before the request is sent, and `--max-tokens` is clamped to the remaining
  context.

The prompt estimate is the documented **chars/4** heuristic over the
serialized request body (the same heuristic the token-aware admission uses):
approximate by design and conservative, since the JSON envelope counts too.
No tokenizer is bundled; the estimate is a guard rail, not a billing number.

## Limits

- plain `http://` only: OMLX runs on this machine, and `https://` is rejected with
  an error rather than ignored
- connect timeout 10 s, read timeout 600 s
- `stats` needs the admin endpoints and a key with admin rights; other commands
  work with any key the server accepts
- `chat` prints the answer to stdout; `--stats` and errors go to stderr, so stdout
  stays pipeable
- Rust ≥ 1.74 · bash 3.2 compatible · `python3` for the shell tools

## Acknowledgements

This project grew inside [Gentle Shell](https://github.com/Gentleman-Programming/gentle-shell).
NaN is a community of builders who share GPUs to run open models at a flat rate
instead of paying per token.

| <a href="https://github.com/Gentleman-Programming/gentle-shell"><img src="https://raw.githubusercontent.com/Gentleman-Programming/gentle-shell/main/assets/gentle-logo-only.png" width="110" alt="Gentle Shell"></a> | <a href="https://nan.builders/?ref=built-with-nan"><picture><source media="(prefers-color-scheme: light)" srcset="https://nan.builders/badge/built-with-nan-light.svg"><img width="266" src="https://nan.builders/badge/built-with-nan-dark.svg" alt="Built with NaN"></picture></a> | <img src="assets/badge.svg" width="248" height="28" alt="Built with omlx-client"> |
|:---:|:---:|:---:|
| **Gentle Shell** | **NaN** | **j.Ai · omlx-client** |
| the shell this project grew inside | shared GPUs for open models at a flat rate | the client this repository ships |

🌹 a wink to both.

In honor of **nan** and **helmcito**.

## License

MIT — see [LICENSE](LICENSE). The Jey Code and j.Ai names and logos are brand
assets and are not covered by the MIT grant.
