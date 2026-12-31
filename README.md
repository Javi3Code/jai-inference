# jai-inference

The inference monorepo: a dependency-free Rust rate limiter, the components
that sit in front of an inference provider and meter what reaches it, and
non-core local runtime adapters.

> **JAI** is a unified control and protection layer for local AI inference,
> independent of the underlying model and runtime (ADR 0004). It sits between
> applications and inference engines and manages what reaches them:
> concurrency and admission, consumption limits, saturation, execution
> lifecycle, loop protection, observability and resource management. It never
> selects or substitutes models — that stays the caller's and the provider's
> job (ADR 0003). The provider-kind taxonomy (ADR 0002) is how new runtimes
> and modalities join without modifying the core.

## Contents

- [Components](#components)
- [Maturity labels](#maturity-labels)
- [How the pieces fit](#how-the-pieces-fit)
- [Jev audio: a non-core sibling](#jev-audio-a-non-core-sibling)
- [Defaults and opt-in features](#defaults-and-opt-in-features)
- [Quick start](#quick-start)
- [Install](#install)
- [Validation](#validation)
- [Dependencies](#dependencies)
- [Docs map](#docs-map)
- [License](#license)

## Components

| Path | What it is |
| --- | --- |
| [`rate-limiter-adapter/`](rate-limiter-adapter/README.md) | Rust crate: slot-based concurrency with TTL reclamation, exact sliding-window RPM limiting with weighted cost per request, priority classes with reserved shares (R8), sample-driven adaptive concurrency limit (R9), FIFO-fair admission, bounded waiter queue, shadow mode + runtime kill switch + enforce fraction, admission probe (R10), rate-limit snapshot (R5) and keyed per-key limiting with a bounded, sharded key table and idle eviction (R1). Timing behavior is testable without real-clock sleeps: `test_clock::FakeClock` plus the additive constructors `RateLimiter::new_with_clock` / `KeyedRateLimiter::try_new_with_clock` (commit `8079ba9`); the default `new` / `try_new` behavior is unchanged |
| [`providers/omlx/`](providers/omlx/README.md) | `omlx-client`: Rust CLI and rate-limited proxy for a local OMLX server; emits the IETF draft-12 `RateLimit-Policy`/`RateLimit` headers on proxied responses and refusals when an RPM policy is configured (R5) |
| [`providers/nan/`](providers/nan/README.md) | `nan-proxy`: Go relay that enforces measured limits in front of the nan provider, and relays its native text-decisions surface ([`POST /v1/decisions`](providers/nan/README.md#the-decisions-surface)) |
| [`providers/jev-audio/`](providers/jev-audio/README.md) | Provisional Jev audio-decision provider wrapper: one-shot audio→typed decision (`choice` / `noul` / `score`) over the pinned Jev-Tiny MLX runtime; `decide` / `doctor` / `capabilities` with a per-run JSON receipt (shared envelope: `provider_kind` + engine-scoped `model_identity` + `admission`); runtime-profile layer (`--profile` / `JEV_AUDIO_PROFILE`, operator configuration only, ADR 0003), declared against the shared [local-profile/v1 contract](contracts/local-profile-v1.schema.json) (`local-profile.json` — a projection of that layer, never a second source); local admission cap (default 1, refusal before the runtime, exit 5) with durable state outside the repo. A provider wrapper, not a proxy, and never a server. Weights CC BY-NC-SA 4.0, code MIT — personal / non-commercial use only |
| [`providers/neutrino-2/`](providers/neutrino-2/README.md) | Local runtime profile adapter for the resident Neutrino-2 endpoint: a declarative `local-profile/v1` profile (`resident-server` shape) plus a one-shot readiness probe runner (stdlib only). It validates, identifies and reports with named failures — a model absent from the declared set is `model-absent`, never a fallback — and adds no server, proxy or daemon of its own |
| [`providers/mflux/`](providers/mflux/README.md) | Local runtime profile adapter for the mflux image runtime: `one-shot-cli` profile plus a one-shot runner with a per-run JSON receipt (engine-scoped identity) and a self-contained admission lease (durable cap, refusal before contact, exit 5); the installed model set resolves from the local-only install preset; never a resident server |
| [`providers/omlx/integrations/pi/`](providers/omlx/integrations/pi/README.md) | Pi / Gentle adapter: keeps a provider catalog in sync, ships the `omlx-docs` subagent |
| [`scripts/check.sh`](scripts/check.sh) | the local validation gate |
| [`scripts/model-registry.sh`](scripts/model-registry.sh) | read-only view of the models omlx and nan expose |
| [`scripts/check-install.sh`](scripts/check-install.sh) | dry-run verifier for both install paths |
| [`bench/`](bench/README.md) | reproducible load harness for the real provider endpoints (python3 stdlib only): named profiles low/mid/high, p50/p95/p99, JSON results with host facts and a provenance field, hard caps (concurrency ≤ 8, 60 s deadline, ≤ 1000 requests per level); never starts a server. [`scripts/bench-load.py`](scripts/bench-load.py) is the earlier single-level predecessor |

## Maturity labels

Each component/surface is labeled **production-proven** vs **provisional /
experimental** on recorded evidence only — `CHANGELOG.md` releases and the
repository's test suites (`scripts/check.sh`). Where the evidence is thin,
the row says so; no label claims more than its evidence.

| Component / surface | Label | Evidence |
| --- | --- | --- |
| rate-limiter core (`rate-limiter-adapter/`) | Production-proven | Foundation of the omlx proxy; zero external dependencies (`rate-limiter-adapter/Cargo.toml`); carries the omlx proxy's real traffic; the workspace suite runs under `scripts/check.sh --full` |
| omlx proxy (`providers/omlx/`) | Production-proven | launchd install path; durable usage/v1 request log (`contracts/usage-v1.schema.json`); suite recorded in `CHANGELOG.md` |
| nan relay (`providers/nan/`) | Production-proven | `go test ./...` (7 packages, `httptest` only); measured direct-vs-through runs against the real provider via `bench/`; suite recorded in `CHANGELOG.md`. Caveat: real-traffic telemetry is a short-window observation, not a stability claim |
| jev-audio wrapper (`providers/jev-audio/`) | Provisional / experimental | Declared "Provisional" since 0.2.0 and hardened through 0.3.0/0.4.0 (real-concurrent-process validation, real-hardware MLX lifecycle proof — `CHANGELOG.md`); remains a non-core sibling with personal / non-commercial use only, and no sustained real-traffic evidence like the two proxies |
| loop-guard (`loop-guard/` + both proxies) | Shipped, opt-in; real-world evidence thin | Default off in both proxies (byte-identical when disabled); cross-language contract tripwires (`contracts/loop-guard.json`, read by both stacks' tests) |
| bench (`bench/`) | Production-proven as measurement tooling (not a runtime surface) | Reproducible load harness with hard caps (`bench/README.md`); bounded soak mode recorded in `CHANGELOG.md` |
| adaptive concurrency (omlx `limits.adaptive`, core R9) | Shipped, opt-in; real-world evidence thin | Feature complete; deterministic injectable-sampler tests; omlx-only by contract (`providers/omlx/README.md`) |
| shadow mode (core admission mode) | Shipped, opt-in; real-world evidence thin | "Decide but do not apply" mode; omlx defaults to `enforce` (`providers/omlx/src/config.rs:183`), so shadow is opt-in; tested, but no recorded use in the local install |

## How the pieces fit

Today `omlx` fronts the local OMLX server and meters through the
dependency-free Rust rate-limiter core, while `nan` fronts the nan cluster and
enforces the same admission discipline with its own Go implementation
(contractual, not code-level).

Applications point at a metering surface, never at a second model server —
one model server per host:

| Surface | Address | What serves it |
| --- | --- | --- |
| OMLX model server | `:8000` | the local OMLX install; no component in this repository starts one |
| omlx proxy | `127.0.0.1:8082` | `omlx-client serve`: loopback forwarding plus limits from the Rust rate-limiter core; loads no models |
| nan relay | `127.0.0.1:8083` | `nan-proxy`: the same admission discipline in Go, driven by a gates artifact |

The Pi / Gentle integration keeps model catalogs in sync with what is served;
[`bench/`](bench/README.md) drives the real endpoints under hard caps and
never starts a server. `providers/jev-audio/` sits outside the core entirely
(below).

### Local runtime profiles

The adapters above and below declare their runtimes against one
language-neutral contract,
[contracts/local-profile-v1.schema.json](contracts/local-profile-v1.schema.json),
that each adapter implements in its own stack — no shared code, no new
resident server, daemon or proxy. A profile carries exactly two lifecycle
shapes: `resident-server` (a port plus a health path; the host defaults to
loopback) and `one-shot-cli` (a binary plus an argv template — a one-shot
runtime never becomes resident). Identity is the engine-scoped pair
`<provider>+<model-id>` (ADR 0002), never a bare model id, and the
anti-router rule (ADR 0003) is structural: the schema declares no field
that selects, substitutes or rewrites a model, endpoint or parameter, so a
model absent from the declared set is a named error, never a fallback. A
one-shot runtime whose CLI surface is per-family declares a per-model
`entry` override — its own binary and argv template. A tracked declaration
may leave `models` empty — which packs are installed stays local — and the
adapter then resolves the installed set, and each model's entry, from the
local-only install preset managed by
[`scripts/local-install-preset.py`](scripts/local-install-preset.py).

## Jev audio: a non-core sibling

> [`providers/jev-audio/`](providers/jev-audio/README.md) is a non-core
> sibling component: a one-shot execution wrapper, not a server or a proxy.
> The gateway core never depends on it and never assumes it exists; a local
> installation activates it through a configuration pointer only.

It is the first `one-shot-cli` provider-kind instance (ADR 0002). Under the
product identity (ADR 0004) Jev is an adapter of a specialized execution
engine; its evolution is toward a runtime-agnostic wrapper, never toward the
core depending on a concrete runtime — the runtime-profile layer is that
evolution's first step. Its admission, run-record and observability
discipline is recorded in the provider contract (§7). Its model weights are
CC BY-NC-SA 4.0 and its declared use is personal / non-commercial. Usage,
profiles, admission and receipts are documented in
[providers/jev-audio/README.md](providers/jev-audio/README.md).

## Defaults and opt-in features

- `serve.max_connections` defaults to 256 (`0` opts out to unbounded). It
  bounds proxy threads, while `max_concurrent` / `max_waiters` bound upstream
  work.
- nan retries are disabled by default (`NAN_PROXY_RETRIES=0`); enabling them
  requires an explicit budget and a caller `Idempotency-Key`.
- Loop guard is opt-in and default off in both proxies; the declared-signature
  policy (nan `NAN_LOOP_GUARD_REQUIRE_TOOL_SIGNATURE`, omlx
  `limits.loop_guard.require_tool_signature`) keeps unsigned traffic unknown,
  so it cannot false-repeat.
- The Pi / Gentle integration under
  [`providers/omlx/integrations/pi/`](providers/omlx/integrations/pi/README.md)
  is optional, not part of the inference core.
- The omlx request log is metadata-only (no bodies, credentials, or headers),
  durable at `~/.omlx/omlx-requests.jsonl`, rotating at 64 MiB.

## Quick start

| Goal | Command |
| --- | --- |
| build all three Rust crates | `cargo build --release` (workspace root) |
| build the Go relay | `cd providers/nan && go build ./...` |
| install the omlx client | `cd providers/omlx && bash bash/install.sh` |
| install the nan relay | `cd providers/nan && bash scripts/install-gentle-shell.sh <gates.json>` |
| check an installation | `scripts/check-install.sh` |
| validate the tree | `scripts/check.sh` |

## Install

`omlx-client` is a Rust binary with two install channels: `cargo install`
(binary only) or `providers/omlx/bash/install.sh` (the full local install).
The `nan` relay is a Go program with its own installer.
`rate-limiter-adapter` and `loop-guard` are workspace libraries consumed as
path dependencies, not installed standalone.

Both component installers are idempotent, preview their work with
`--dry-run`, and reverse it with `--uninstall`. Neither writes anything into
this repository.

| Component | Installer | What it writes |
| --- | --- | --- |
| omlx-client | `providers/omlx/bash/install.sh` | the binary (default `~/.local/bin`), a sourced block in the shell rc, a client config file when absent, the `omlx-docs` subagent when a Gentle install is present; with `--launchd` a macOS launchd agent that runs `omlx-client serve` |
| nan relay | `providers/nan/scripts/install-gentle-shell.sh <gates.json>` | `~/.local/bin/nan-proxy`, a copy of the gates artifact; only with `--limits` / `--wire-pi`, a limits override copy and a model-refresh job; on macOS the relay runs as a launchd job |
| local install preset (operator artifact) | `scripts/local-install-preset.py` | the managed artifact `~/.config/jai-inference/local-install.json`, outside every repository and never committed: which local runtime profiles are installed on this host plus the one-shot model→entry mapping the adapters resolve; idempotent, previews with `--dry-run`, reverses with `--uninstall` — which removes only an artifact carrying the script's managed marker (`managed_by`, exact value documented in the script) and passing strict schema validation, refusing any other target byte-intact (the exact 4-key baseline artifact — `preset_version` + `registry_source` + `note` + `providers`, no marker — written by the baseline version of the script is refused with an actionable detail naming the migration step: re-run the script with the same declaration flags so it is rewritten atomically with the marker, or delete-and-recreate with the same flags — never auto-deleted; the minimal two-key `preset_version`+`providers` shape is foreign JSON and keeps the generic refusal) — and refuses any destination resolving inside the checkout; every target read before parsing is bounded (a 1 MiB cap, decode/OS errors refused by name) |

Flags and every destination: [providers/omlx](providers/omlx/README.md#install)
and [providers/nan](providers/nan/README.md#install-into-gentle-shell).

### Binary only (cargo)

Requires a Rust toolchain. Installs the full binary — including the `serve`
subcommand — to `~/.cargo/bin`:

```bash
cargo install --git https://github.com/Javi3Code/jai-inference omlx-client
```

This is binary-only: it does not write the client config, the shell-rc block,
the `omlx-docs` subagent, or the launchd agent. For the full local install —
config, shell integration, the `omlx-docs` subagent, and the launchd agent —
use `providers/omlx/bash/install.sh` as documented above.

### Verify an installation

```bash
scripts/check-install.sh          # one line per item
scripts/check-install.sh --keep   # keep the isolated prefix and print its path
scripts/check-install.sh --home DIR
```

It checks that the installed binaries exist and are executable, that the
installers are `bash -n` clean and advertise `--dry-run` and `--uninstall`,
and that every write an installer makes targets a documented destination. It
then runs both installers with `--dry-run` against a temporary HOME-like
prefix: each must report what it would write, name only destinations inside
that prefix or this checkout, and write nothing. It also exercises the local
install preset manager under the same isolated prefix: parse-clean, flags
advertised, the create / idempotent re-run / `--uninstall` lifecycle, and
the refusal of any destination inside the checkout. It exits non-zero on any
failed check.

## Validation

CI runs the same gate: `.github/workflows/ci.yml` executes `scripts/check.sh`
(fast mode) on every push and pull request, runs `scripts/check.sh --full`
with `JAI_ALLOW_HEAVY_CHECKS=1` under the same two-thread cap, and a separate
job runs dependency and vulnerability analysis (`cargo audit`, `go vet ./...`,
`govulncheck`). The install verification `scripts/check-install.sh` stays
local-only; full mode on this host is covered below.

The gate is reproducible locally: `scripts/check.sh` stops at the first
failure and prints every step with its exit status.

```bash
scripts/check.sh          # fast mode (default): fmt, lint, build — no tests
scripts/check.sh rust     # only the Rust components
scripts/check.sh go       # only providers/nan
scripts/check.sh --full   # fast checks plus the test suites
```

| Component | Fast mode | With `--full` |
| --- | --- | --- |
| Rust | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` | plus `cargo test --all -- --test-threads=1` |
| `providers/nan` | `gofmt -l .` (must be empty), `go vet ./...`, `go build ./...` | plus `go test -race ./...` |

Full mode refuses to run unless `JAI_ALLOW_HEAVY_CHECKS=1` is exported, and
caps every Rust test invocation at two threads. The install paths have their
own verifier: `scripts/check-install.sh`, above.

The portable Python suites run under `--full`: the jev-audio suite, the bench
self-tests and the local-profile/v1 contract tripwire — `scripts/check.sh
--full` runs `python -m unittest discover -s scripts -p
test_local_profile_contract.py`, which validates both fixture profiles
against `contracts/local-profile-v1.schema.json` and holds the anti-router
and shape rejections. The adapter and preset suites are standalone,
stdlib-only and hermetic (stub CLIs, temp presets, isolated state — no real
runtime, no host inventory):

```bash
python3 -m unittest discover -s scripts -p test_local_profile_contract.py  # contract tripwire; wired into check.sh --full
python3 -m unittest discover -s scripts -p test_local_install_preset.py   # the local install preset manager
cd providers/neutrino-2 && python3 -m unittest discover -s tests          # probe suite (fake in-process server)
cd providers/mflux && python3 -m unittest discover -s tests                # runner suite (stub per-family CLIs)
```

## Dependencies

The Rust components keep their dependency surface minimal:

- `rate-limiter-adapter` has zero external dependencies — `std::sync` and
  `std::time` only ([rate-limiter-adapter/README.md](rate-limiter-adapter/README.md)).
- `omlx-client` links two workspace-internal crates by path,
  `jai-inference-rate-limiter-adapter` and `loop-guard`
  ([providers/omlx/Cargo.toml](providers/omlx/Cargo.toml)); they live in this
  repository, they are not external crates.
- Beyond those path dependencies, the omlx proxy's only external crate is
  `serde_json`.

## Docs map

| Path | What it covers |
| --- | --- |
| [CHANGELOG.md](CHANGELOG.md) | release history |
| [LICENSE.md](LICENSE.md) | the MITNC-1.0 license text |
| [contracts/loop-guard.json](contracts/loop-guard.json) | the loop-guard wire contract shared by both proxies: detector thresholds (repeat-signature, burn-rate, no-progress, cycle), header names, actions, break prompt |
| [contracts/usage-v1.schema.json](contracts/usage-v1.schema.json) | the shared per-request usage record (usage/v1), emitted by both proxies |
| [contracts/local-profile-v1.schema.json](contracts/local-profile-v1.schema.json) | the local-profile/v1 contract: the language-neutral runtime-profile declaration — lifecycle shapes, engine-scoped identity, the anti-router rule, per-model entry overrides |
| [providers/omlx/README.md](providers/omlx/README.md) | omlx-client: commands, the serve proxy, limits, adaptive control, loop guard, admin endpoints, configuration |
| [providers/nan/README.md](providers/nan/README.md) | nan-proxy: the gates artifact, limits, routes, usage log, metrics, loop guard, install |
| [providers/nan/docs/gates-settings.md](providers/nan/docs/gates-settings.md) | the gates settings reference |
| [providers/jev-audio/README.md](providers/jev-audio/README.md) | the Jev wrapper: usage, runtime profiles, admission, receipts |
| [providers/neutrino-2/README.md](providers/neutrino-2/README.md) | the Neutrino-2 adapter: profile declaration, readiness probe, named failures |
| [providers/mflux/README.md](providers/mflux/README.md) | the mflux adapter: profile declaration, one-shot runner, admission lease, preset resolution |
| [providers/omlx/integrations/pi/README.md](providers/omlx/integrations/pi/README.md) | the Pi / Gentle catalog sync and the `omlx-docs` subagent |
| [rate-limiter-adapter/README.md](rate-limiter-adapter/README.md) | the crate's public surface and behaviors |
| [bench/README.md](bench/README.md) | reproducing load benchmarks |

## License

MIT + NO CLAUDE License (MITNC-1.0) — see [LICENSE.md](LICENSE.md). The Jey
Code and j.Ai names and logos are brand assets and are not covered by the MIT
grant.

Every component in this monorepo is covered by the root MITNC-1.0 declaration;
the Rust crates reference it via `license-file` because MITNC-1.0 is not an
SPDX identifier. `providers/jev-audio` additionally carries CC BY-NC-SA 4.0
on its model weights and is declared for personal / non-commercial use only.
