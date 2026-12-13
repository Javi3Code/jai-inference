---
name: omlx-provider-master
description: omlx_provider, omlx-client, skill maestra, master skill, trust workspace, trusted workspace, omlx doctor, sync Pi provider, instalar omlx, omlx config. Manages omlx-client installation, configuration, and Pi integration.
license: Apache-2.0
metadata:
  author: gentleman-programming
  version: "1.0"
---

## Activation Contract

Invoke this skill when managing the `omlx-client` lifecycle, configuring the local OMLX environment, or synchronizing the Pi agent model list.

**Do NOT activate for:**
- General questions about the OMLX server that do not involve managing the client or Pi.
- Bypassing the repository's README for general setup instructions.
- Tasks outside the `providers/omlx` scope.

## Hard Rules

- **Never** read or print secret files (`.env`, `*.pem`, `*.key`, `auth.json`, `secrets/`).
- **Never** attempt to edit `target/` or files inside `.gitignore`.
- **Always** use `omlx-client` for server interactions, not direct `curl` unless specified.
- **Always** respect the `trusted-workspace` boundary; do not attempt to install or publish outside authorized paths.
- **Always** use English for all technical artifacts and documentation.

### Single model server: exactly one per host
This host runs exactly ONE model server: the native, launchd-supervised job `sh.brew.omlx` (`/opt/homebrew/opt/omlx/bin/omlx serve`, `OMLX_SUPERVISED=launchd`) on `http://127.0.0.1:8000` — the endpoint `~/ai_suite/configs/omlx/env.json` declares as `base_url`.

- Never start a second `omlx serve` / `omlx-server`: not on another port, not for one task, not with a `model_dir` override. A second instance shares the same `~/.omlx` (settings, model registry, SSD cache directory) and splits unified memory against the first.
- `omlx-client serve` on `:8082` is a loopback forwarder to `:8000`, not a second server: it stays allowed and loads no models.
- `server.port` in `~/.omlx/settings.json` stays `8000`; changing it is how a second instance takes the configured port while the native job keeps the old one.
- Verify before diagnosing the runtime: `lsof -nP -iTCP -sTCP:LISTEN | grep omlx` must show one model server on `:8000`.
- Measured cost of breaking it (2026-12-07; same server pid, same model, same config, only the duplicate removed): a second instance on `:8822` started by another Pi session held ~28.9 GiB and collapsed the native server's dynamic ceiling from 104.09 GB to 50.04 GB (static cap 120.00 GB). Even a 12-token request failed with HTTP 400 `oMLX prefill memory guard rejected this prompt` (KV+SDPA 2.24 MB; prefill limit 46.02 GB, below current 46.73 GB). After stopping that process: HTTP 200, `pressure_level: ok`, and a 118,308-token prompt served with TTFT 21.6 s cold and 0.49 s warm (118,293 of 118,308 tokens reused).

## Decision Gates

| Scenario | Action |
| --- | --- |
| Missing config | Run `bash bash/init-config.sh` |
| New model detected | Run `bash integrations/pi/sync-models.sh` |
| Installation needed | Run `bash bash/install.sh` |
| Reinstall after code changes | Follow `references/reinstall.md` (binary + proxy + Pi sync + doctor) |
| Configuration doubt | Run `omlx-client doctor` |

## Execution Steps

1. **Verify Environment:** Run `omlx-client doctor` to check connectivity and configuration.
2. **Manage Installation:** Use `bash bash/install.sh` for deployment; use `--dry-run` first.
3. **Synchronize Pi:** Execute `bash integrations/pi/sync-models.sh` to update `models.json`.
4. **Configure:** Modify `~/ai_suite/configs/omlx/env.json` or `~/.omlx/settings.json` as required.
5. **Verify Changes:** Before claiming success, run the appropriate verification command from the repo:
   - Unit: `cargo test --release`
   - Integration: `bash tests/run.sh`
   - Bash/Pi: `bash tests/run-bash.sh`
   - E2E: `bash tests/e2e-real.sh`
   - Pre-push: `bash tests/publish-check.sh`
   (See `references/omlx-provider-facts.md` for coverage details).
6. **Proxy Check:** Use `omlx-client serve` to verify the session-aware proxy (includes `/healthz`).

## Output Contract

- **Commands:** Return exact command lines and observed exit codes.
- **Success:** Report `ok` status with brief summary.
- **Failure:** Report `fail` status with error message and suggested fix.
- **Verbatim:** Return command output (stdout/stderr) as evidence.

## References

- [omlx-provider-facts](references/omlx-provider-facts.md)
- [trusted-workspace](references/trusted-workspace.md)
- [reinstall](references/reinstall.md) — runbook: refresh binary, proxy (rate limiter + logs) and Pi wiring after code changes
- [omlx-local-models](../../../../../local_llm/.agents/skills/omlx-local-models/SKILL.md) — master skill for OMLX runtime tuning, state inspection, model adoption and research refresh on this Apple Silicon host (stays in the `local_llm` workspace)
