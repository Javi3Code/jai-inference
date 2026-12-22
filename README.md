# jai-inference

The inference monorepo: one dependency-free Rust rate limiter, and the two
components that sit in front of an inference provider and meter what reaches it.

## What JAI does

JAI is a unified control and protection layer for local AI inference,
independent of the underlying model and runtime
([ADR 0004](docs/adr/0004-unified-control-layer.md)). It sits between
applications and inference engines and manages what reaches them: concurrency
and admission, consumption limits, saturation, execution lifecycle, loop
protection, observability and resource management. It never selects or
substitutes models — that stays the caller's and the provider's job
([ADR 0003](docs/adr/0003-proxy-not-router.md)). The provider-kind taxonomy
([ADR 0002](docs/adr/0002-provider-kind-taxonomy.md)) is how new runtimes and
modalities join without modifying the core. Today two proxies share one
dependency-free Rust rate-limiter core: `omlx` fronts the local OMLX server,
`nan` fronts the nan cluster.

| Path | What it is |
| --- | --- |
| [`rate-limiter-adapter/`](rate-limiter-adapter/) | Rust crate: slot-based concurrency with TTL reclamation, exact sliding-window RPM limiting with weighted cost per request, priority classes with reserved shares (R8), sample-driven adaptive concurrency limit (R9), FIFO-fair admission, bounded waiter queue, shadow mode + runtime kill switch + enforce fraction, admission probe (R10), rate-limit snapshot (R5) and keyed per-key limiting with a bounded, sharded key table and idle eviction (R1) |
| [`providers/omlx/`](providers/omlx/) | `omlx-client`: Rust CLI and rate-limited proxy for a local OMLX server; emits the IETF draft-12 `RateLimit-Policy`/`RateLimit` headers on proxied responses and refusals when an RPM policy is configured (R5) |
| [`providers/nan/`](providers/nan/) | `nan-proxy`: Go relay that enforces measured limits in front of the nan provider |
| [`providers/jev-audio/`](providers/jev-audio/) | Provisional Jev audio-decision provider wrapper: one-shot audio→typed decision (`choice` / `noul` / `score`) over the pinned Jev-Tiny MLX runtime; `decide` / `doctor` / `capabilities` with a per-run JSON receipt (shared envelope: `provider_kind` + engine-scoped `model_identity` + `admission`). Runtime-profile layer: a declared profile carries runtime/checkpoint identity, format requirements and timeout bounds, so new runtimes join without core changes (`--profile` / `JEV_AUDIO_PROFILE`; operator configuration only, ADR 0003). Local admission cap (default 1, refusal before the runtime is contacted, exit 5) with durable state outside the repo. A provider wrapper, not a proxy, and never a server. Weights CC BY-NC-SA 4.0, code MIT — personal / non-commercial use only |
| [`providers/omlx/integrations/pi/`](providers/omlx/integrations/pi/) | Pi / Gentle adapter: keeps a provider catalog in sync, ships the `omlx-docs` subagent |
| [`scripts/check.sh`](scripts/check.sh) | the local validation gate |
| [`scripts/check-install.sh`](scripts/check-install.sh) | dry-run verifier for both install paths |
| [`scripts/model-registry.sh`](scripts/model-registry.sh) | read-only view of the models omlx and nan expose |
| [`bench/`](bench/) | Reproducible load harness for the real provider endpoints (python3 stdlib only): named profiles low/mid/high, p50/p95/p99, JSON results with host facts and a provenance field, hard caps (concurrency ≤ 8, 60 s deadline, ≤ 1000 requests per level); never starts a server. `bench/README.md` documents reproduction; [`scripts/bench-load.py`](scripts/bench-load.py) is the earlier single-level predecessor |

### Jev Audio: non-core sibling backend

[`providers/jev-audio/`](providers/jev-audio/) is a non-core sibling component:
a one-shot execution wrapper, not a server or a proxy. The gateway core never
depends on it and never assumes it exists; a local installation activates it
through a configuration pointer only. Under the product identity ([ADR 0004](docs/adr/0004-unified-control-layer.md)) Jev is an adapter of a specialized execution engine; its evolution is toward a runtime-agnostic wrapper, never toward the core depending on a concrete runtime — the runtime-profile layer is that evolution's first step. It is the first `one-shot-cli` provider-kind instance ([ADR 0002](docs/adr/0002-provider-kind-taxonomy.md)); its admission, run-record and observability discipline is recorded in [docs/provider-contract.md §7](docs/provider-contract.md). Its model weights are CC BY-NC-SA 4.0 and
its declared use is personal / non-commercial.

Runtime profile layer: the wrapper core reads an active runtime profile
(`jev_audio/profiles.py`) — runtime identity, checkpoint identity, audio
format requirements and the timeout bound — instead of hardcoded pins, so a
new runtime joins by declaring a profile without modifying the core
([ADR 0002](docs/adr/0002-provider-kind-taxonomy.md)). Select it with
`--profile NAME`; precedence is flag > `JEV_AUDIO_PROFILE` env > default
profile, and an unknown name is a clean exit 2. Profile choice is operator
configuration: the wrapper never auto-selects or substitutes a profile or
model from input content ([ADR 0003](docs/adr/0003-proxy-not-router.md)).

Resource management: `decide` takes a lease under a conservative local
admission cap (default 1; `--max-concurrent` / `JEV_AUDIO_MAX_CONCURRENT`)
with durable state outside the repo (`admission.json` under the data dir).
When the cap is held, the run is refused BEFORE the runtime is contacted —
exit 5 with a refusal receipt — and stale leases are reclaimed lazily (dead
pid / TTL). `doctor` and `capabilities` report an additive
`admission: {cap, active, refused_total}` block. Every receipt carries the
shared envelope — `provider_kind: "one-shot-cli"` and the engine-scoped
`model_identity: "jev-audio+<checkpoint repo>@<sha>"` (never the bare model
id) — plus an `admission` field. Admission and caps are resource decisions
only: they never select, substitute or rewrite the model, checkpoint or
parameters ([ADR 0003](docs/adr/0003-proxy-not-router.md)).

## Defaults and opt-in features

- `serve.max_connections` defaults to 256 (`0` opts out to unbounded). It
  bounds proxy threads, while `max_concurrent` / `max_waiters` bound upstream
  work.
- nan retries are disabled by default (`NAN_PROXY_RETRIES=0`); enabling them
  requires an explicit budget and a caller `Idempotency-Key`.
- Loop guard is opt-in and default off in both proxies.
- The Pi / Gentle integration under
  [`providers/omlx/integrations/pi/`](providers/omlx/integrations/pi/) is
  optional, not part of the inference core.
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
(binary only) or `providers/omlx/bash/install.sh` (the full local install). The
`nan` relay is a Go program with its own installer. `rate-limiter-adapter` and
`loop-guard` are workspace libraries consumed as path dependencies, not
installed standalone.

Both installers are idempotent, preview their work with `--dry-run`, and reverse
it with `--uninstall`. Neither writes anything into this repository.

| Component | Installer | What it writes |
| --- | --- | --- |
| omlx-client | `providers/omlx/bash/install.sh` | the binary (default `~/.local/bin`), a sourced block in the shell rc, a client config file when absent, the `omlx-docs` subagent when a Gentle install is present; with `--launchd` a macOS launchd agent that runs `omlx-client serve` |
| nan relay | `providers/nan/scripts/install-gentle-shell.sh <gates.json>` | `~/.local/bin/nan-proxy`, a copy of the gates artifact; only with `--limits` / `--wire-pi`, a limits override copy and a model-refresh job; on macOS the relay runs as a launchd job |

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
that prefix or this checkout, and write nothing. It exits non-zero on any
failed check.

## Validation

CI runs the same gate: `.github/workflows/ci.yml` executes `scripts/check.sh`
(fast mode) on every push and pull request, runs `scripts/check.sh --full` with
`JAI_ALLOW_HEAVY_CHECKS=1` under the same two-thread cap, and a separate job
runs dependency and vulnerability analysis (`cargo audit`, `go vet ./...`,
`govulncheck`). The install verification `scripts/check-install.sh` stays
local-only; full mode on this host is covered below.

The gate is reproducible locally: `scripts/check.sh` stops at the first failure
and prints every step with its exit status.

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

## License

MIT + NO CLAUDE License (MITNC-1.0) — see [LICENSE.md](LICENSE.md). The Jey Code and j.Ai names and logos are brand
assets and are not covered by the MIT grant.

Every component in this monorepo is covered by the root MITNC-1.0 declaration;
the Rust crates reference it via `license-file` because MITNC-1.0 is not an
SPDX identifier. `providers/jev-audio` additionally carries CC BY-NC-SA 4.0 on
its model weights and is declared for personal / non-commercial use only.
