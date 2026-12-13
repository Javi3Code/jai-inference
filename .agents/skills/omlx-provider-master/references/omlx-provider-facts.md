# omlx-provider facts

## Core
- Binary name: `omlx-client` (`providers/omlx/README.md:26`)
- Build command: `cargo build --release` (`providers/omlx/README.md:55`)
- Install command: `bash bash/install.sh` (`providers/omlx/README.md:56`)
- Init command: `bash bash/init-config.sh` (`providers/omlx/README.md:57`)

## Configuration
- Machine-local config file: `~/ai_suite/configs/omlx/env.json` (default) (`providers/omlx/README.md:290`)
- Server settings file: `~/.omlx/settings.json` (default) (`providers/omlx/README.md:291`)
- Layered precedence: Environment > Config file > Settings file (`providers/omlx/src/config.rs:3`)

## Subcommands
- `chat`: one prompt, streamed by default (`providers/omlx/README.md:75`)
- `serve`: session-aware proxy (`providers/omlx/README.md:82`)
- `models`: list models (`providers/omlx/src/main.rs:69`)
- `stats`: usage counters (`providers/omlx/src/main.rs:70`)
- `config`: print resolved config (`providers/omlx/src/main.rs:73`)
- `setup`: write default model (`providers/omlx/src/main.rs:71`)
- `doctor`: check wiring (`providers/omlx/README.md:80`)

## Doctor Checks
- Config resolves, key is available, server answers, default model is served, each endpoint name is correct, Pi's `models.json` matches (`providers/omlx/README.md:80`)

## Pi Integration
- `providers/omlx/integrations/pi/sync-models.sh` regenerates the `omlx` provider block in `~/.gentle-shell/agent/models.json` (`providers/omlx/integrations/pi/README.md:4`)
- `providers/omlx/bash/install.sh` installs `agents/omlx-docs.md` into `~/.gentle-shell/agent/agents/` (`providers/omlx/bash/install.sh:206`)

## Tests
- Unit tests: `cargo test --release` (`providers/omlx/README.md:370`)
- Integration tests: `bash tests/run.sh` using `tests/fake_omlx.py` (`providers/omlx/README.md:371`)
- Bash & Pi sync: `bash tests/run-bash.sh` (`providers/omlx/README.md:372`)
- End-to-end: `bash tests/e2e-real.sh` (`providers/omlx/README.md:373`)
- Pre-push: `bash tests/publish-check.sh` (`providers/omlx/README.md:374`)

## Invariants and Gotchas
- `omlx-client` does not shadow `omlx` on `PATH` (`providers/omlx/README.md:26`)
- `trust_remote_code: true` is required for certain models like Qwen4 (`providers/omlx/odd/tasks/dual-model-routing.md:49`)

## Unconfirmed
- (No unconfirmed facts found)
