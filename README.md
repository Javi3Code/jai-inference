# jai-inference

The inference monorepo: the core rate limiter and the provider components of
the local AI stack, organized by layer.

## Layout

```
rate-limiter-adapter/       — the core rate limiter crate (Rust workspace root)
providers/
  ├── omlx/                 — omlx-client: augments the OMLX CLI (chat with
  │                           reasoning control, model discovery, stats, Pi
  │                           config sync); migrated from
  │                           local_llm/scripts/omlx_provider (bf0ae12)
  └── nan/                  — Go local relay that puts measured limits in front
                              of the nan provider; moved in with full history
                              via git subtree (e0c0c0a)
.agents/skills/
  └── (component master skills: rate-limiter-master, nan-master,
       omlx-provider-master — moved in adb18e6; jai-inference-gateway — ab1b28f;
       local-only, gitignored like docs/ and odd/)
docs/, odd/                 — local-only working records (architecture,
                              migration, ODD handoffs); intentionally untracked
```

`providers/` holds the provider components: `omlx` (the omlx-client Rust crate)
and `nan` (the Go relay). Smart-retrieval is no longer part of this monorepo; it
lives in the sibling repo `jai_org_tools/smart-retrieval`.

`docs/`, `odd/` and `.agents/` are local-only working records: they are edited
on disk and intentionally not tracked (`.gitignore`; `docs/` and `odd/` since
commit `e917db0`).

## rate-limiter-adapter (core)

Concurrency + requests-per-minute (RPM) adapter for AI inference providers,
with TTL-based slot reclamation.

### Core features

- **Slot-based concurrency control** — bounded number of concurrent requests;
  the pool never grows beyond `max_concurrent`
- **TTL reclamation** — leases held past their TTL are zombies, reclaimed
  lazily on acquire (no background thread); a late `drop` of a reclaimed
  zombie is a no-op
- **RPM limiting** — optional exact sliding window (`max_requests_per_minute`)
  composed with concurrency: a request needs both free capacity and rate budget
- **Zero external dependencies** — pure `std::sync` + `std::time`
- **Provider-agnostic** — any AI provider can plug in

### Usage

```rust
use jai_inference_rate_limiter_adapter::{Config, RateLimiter};

let config = Config::builder()
    .max_concurrent(5)
    .slot_ttl(Duration::from_secs(300))
    .max_requests_per_minute(60)   // optional; omit to disable RPM
    .build();
let rl = RateLimiter::new(config);

// Blocks until capacity AND rate budget are available
let slot = rl.acquire().expect("rate limited");
// … do inference request …
drop(slot); // returns the slot to the pool
```

## providers/nan

The nan (nan.builders) provider component: a Go local relay that puts measured
limits in front of the nan provider. Build and test it from this directory with
`go build ./...` and `go test ./...`.

## Install

Two install paths, each owned by its component. Both are idempotent, both
preview their work with `--dry-run`, and both can be reversed with
`--uninstall`. Nothing either installer writes lives in this repository.

| component | installer | preview | uninstall | destinations |
| --- | --- | --- | --- | --- |
| omlx-client (`providers/omlx`) | `bash bash/install.sh` | `--dry-run` | `--uninstall` | `~/.local/bin/omlx-client`; the `omlx-client` block in `~/.zshrc`; `~/ai_suite/configs/omlx/env.json` when absent; the `omlx-docs` subagent when a Gentle install is present; with `--launchd`, the agent below |
| nan relay (`providers/nan`) | `bash scripts/install-gentle-shell.sh <gates.json>` | `--dry-run` | `--uninstall` | `~/.local/bin/nan-proxy`; `~/ai_suite/configs/nan/gates.json`; the agent below |

The launchd agents:

| label | plist | runs |
| --- | --- | --- |
| `com.javitxy.omlx-client-serve` | `~/Library/LaunchAgents/com.javitxy.omlx-client-serve.plist` | `<prefix>/omlx-client serve --request-log ~/omlx-requests.jsonl` |
| `com.javitxy.nan-proxy` | `~/Library/LaunchAgents/com.javitxy.nan-proxy.plist` | `<prefix>/nan-proxy --gates ~/ai_suite/configs/nan/gates.json --listen 127.0.0.1:8083` |

`install.sh --launchd` writes the omlx agent only when it is absent; an agent
that runs a different binary is reported and left alone. `--uninstall` removes
an agent only when it runs that installer's own binary, so it cannot take down
an unrelated job. The nan installer writes and removes its agent in both
install and uninstall mode.

### Verify an installation

```bash
scripts/check-install.sh          # every check, one line each
scripts/check-install.sh --keep   # keep the isolated prefix and print its path
```

One check per item: the installed binaries exist and are executable; each
agent's `Label` matches its filename and runs a binary that exists; both
installers are `bash -n` clean, advertise `--dry-run` and `--uninstall`, and
write only to documented destinations. It then runs both installers with
`--dry-run` against a temporary HOME-like prefix (`--home DIR` supplies one
instead), requiring that they report what they would write, that every
reported destination is inside that prefix or this checkout, and that they
write nothing at all. It exits non-zero on any failed check.

It never previews against a live target (both wrappers hardcode `--dry-run`),
it never restarts a service, and it never reads the machine-local configs, so
nothing they hold can be printed; the plists and installed binaries are hashed
before and after to prove they were not touched.

### Reinstalling a served binary

Copying over a binary that launchd is running does not work: `cp` over
`~/.local/bin/omlx-client` while the agent was loaded, followed by a bootstrap
of the agent, was rejected with `OS_REASON_CODESIGNING` and the proxy stayed
down until the file was replaced by a new vnode. Both installers copy with
`install -m 755`, which writes a temporary file and renames it into place: the
running job keeps its old file and the next bootstrap picks up the new one.
Never `cp` over a live served binary, and follow any replacement with a
bootout/bootstrap of the agent (`bash bash/install.sh --launchd` does both).
`scripts/check-install.sh` fails if an installer ever copies with `cp` or `mv`.

## Validation

This repository does not use GitHub CI. The gate is local and reproducible:
`scripts/check.sh`. It fails on the first failure and prints each step with
its exit status.

```bash
scripts/check.sh          # fast mode (default): fmt, lint, build — no tests
scripts/check.sh rust     # only the Rust components
scripts/check.sh go       # only providers/nan
scripts/check.sh --full   # fast checks plus every test suite
```

What it covers:

- Rust: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and
  in full mode `cargo test --all -- --test-threads=1`
- Go (`providers/nan`): `gofmt -l .` (emptiness gate), `go vet ./...`,
  `go build ./...`, and in full mode `go test ./...`

The install paths have their own verifier, `scripts/check-install.sh` (see
[Install](#install)): it checks both paths and both launchd agents without ever
running a live install.

Safety notes:

- **Thread budget.** This host kernel-panicked twice from the
  rate-limiter-adapter test binaries spawning thousands of OS threads. Full
  mode refuses to run tests unless `JAI_ALLOW_HEAVY_CHECKS=1` is exported, and
  caps every Rust test invocation to two threads (`RAYON_NUM_THREADS=2`,
  `TOKIO_WORKER_THREADS=2`, `-- --test-threads=1`). Fast mode is the default
  precisely so a routine run cannot start thousands of threads.
- **Do not run full mode while a large model is resident on this host.**

## License

MIT