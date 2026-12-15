# jai-inference

The inference monorepo: one dependency-free Rust rate limiter, and the two
components that sit in front of an inference provider and meter what reaches it.
MIT licensed — see [LICENSE](LICENSE).

| Path | What it is |
| --- | --- |
| [`rate-limiter-adapter/`](rate-limiter-adapter/) | Rust crate: slot-based concurrency with TTL reclamation, exact sliding-window RPM limiting, FIFO-fair admission |
| [`providers/omlx/`](providers/omlx/) | `omlx-client`: Rust CLI and rate-limited proxy for a local OMLX server |
| [`providers/nan/`](providers/nan/) | `nan-proxy`: Go relay that enforces measured limits in front of the nan provider |
| [`providers/omlx/integrations/pi/`](providers/omlx/integrations/pi/) | Pi / Gentle adapter: keeps a provider catalog in sync, ships the `omlx-docs` subagent |
| [`scripts/check.sh`](scripts/check.sh) | the local validation gate |
| [`scripts/check-install.sh`](scripts/check-install.sh) | dry-run verifier for both install paths |

## Quick start

| Goal | Command |
| --- | --- |
| build both Rust crates | `cargo build --release` (workspace root) |
| build the Go relay | `cd providers/nan && go build ./...` |
| install the omlx client | `cd providers/omlx && bash bash/install.sh` |
| install the nan relay | `cd providers/nan && bash scripts/install-gentle-shell.sh <gates.json>` |
| check an installation | `scripts/check-install.sh` |
| validate the tree | `scripts/check.sh` |

## Install

Both installers are idempotent, preview their work with `--dry-run`, and reverse
it with `--uninstall`. Neither writes anything into this repository.

| Component | Installer | What it writes |
| --- | --- | --- |
| omlx-client | `providers/omlx/bash/install.sh` | the binary (default `~/.local/bin`), a sourced block in the shell rc, `~/ai_suite/configs/omlx/env.json` when absent, the `omlx-docs` subagent when a Gentle install is present, and with `--launchd` the agent below |
| nan relay | `providers/nan/scripts/install-gentle-shell.sh <gates.json>` | `~/.local/bin/nan-proxy`, `~/ai_suite/configs/nan/gates.json`, the agent below, and — only with `--limits` / `--wire-pi` — the limits copy and the model refresh job |

Flags and every destination: [providers/omlx](providers/omlx/README.md#install)
and [providers/nan](providers/nan/README.md#install-into-gentle-shell).

launchd agents (macOS):

| Label | Plist | Runs |
| --- | --- | --- |
| `com.javitxy.omlx-client-serve` | `~/Library/LaunchAgents/com.javitxy.omlx-client-serve.plist` | `<prefix>/omlx-client serve --request-log ~/omlx-requests.jsonl` |
| `com.javitxy.nan-proxy` | `~/Library/LaunchAgents/com.javitxy.nan-proxy.plist` | `<prefix>/nan-proxy --gates ~/ai_suite/configs/nan/gates.json --listen 127.0.0.1:8083` |
| `com.javitxy.nan-model-sync` | `~/Library/LaunchAgents/com.javitxy.nan-model-sync.plist` | the installed model refresh, at each launchd load and daily at 04:17 local |

An agent is written only when it is absent or already runs the binary its
installer owns; a plist that runs another program is reported and left
byte-identical. `--uninstall` removes an agent only when it runs that
installer's own binary, so it cannot take down an unrelated job.

### Verify an installation

```bash
scripts/check-install.sh          # one line per item
scripts/check-install.sh --keep   # keep the isolated prefix and print its path
scripts/check-install.sh --home DIR
```

It checks that the installed binaries exist and are executable, that each
agent's `Label` matches its filename and runs a binary that exists, that both
installers are `bash -n` clean and advertise `--dry-run` and `--uninstall`, and
that every write an installer makes targets a documented destination. It then
runs both installers with `--dry-run` against a temporary HOME-like prefix:
each must report what it would write, name only destinations inside that prefix
or this checkout, and write nothing. It never previews against a live target,
never restarts a service, never reads the machine-local configs, and hashes the
real plists and binaries before and after to prove they were untouched. It
exits non-zero on any failed check.

### Replacing a served binary

Never `cp` over a binary launchd is running: the running job keeps the old file
mapped, and a `bootstrap` of the agent can be refused with
`OS_REASON_CODESIGNING`, leaving the proxy down until the path holds a new
vnode. Both installers copy with `install -m 755` (write beside, rename into
place), and the omlx installer follows a replacement with `bootout` +
`bootstrap` of the agent. `scripts/check-install.sh` fails if an installer ever
copies with `cp` or `mv` onto a served binary.

## Validation

There is no CI. The gate is local and reproducible: `scripts/check.sh` stops at
the first failure and prints every step with its exit status.

```bash
scripts/check.sh          # fast mode (default): fmt, lint, build — no tests
scripts/check.sh rust     # only the Rust components
scripts/check.sh go       # only providers/nan
scripts/check.sh --full   # fast checks plus the test suites
```

| Component | Fast mode | With `--full` |
| --- | --- | --- |
| Rust | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` | plus `cargo test --all -- --test-threads=1` |
| `providers/nan` | `gofmt -l .` (must be empty), `go vet ./...`, `go build ./...` | plus `go test ./...` |

The install paths have their own verifier: `scripts/check-install.sh`, above.

**Thread budget.** Full mode refuses to run unless `JAI_ALLOW_HEAVY_CHECKS=1` is
exported, and caps every Rust test invocation at two threads
(`RAYON_NUM_THREADS=2`, `TOKIO_WORKER_THREADS=2`, `-- --test-threads=1`): the
rate-limiter test binaries once spawned thousands of OS threads at once and
panicked the host kernel. Do not run full mode while a large model is resident
on the same machine.

## License

MIT — see [LICENSE](LICENSE). The Jey Code and j.Ai names and logos are brand
assets and are not covered by the MIT grant.
