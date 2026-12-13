# Reinstall runbook

Use when provider code changed (new commands, fixes) and the machine-local
binary + Pi wiring must be refreshed. Idempotent; every step says what it did.

All commands run from `providers/omlx/`.

## 1. Build and install the binary

```bash
bash bash/install.sh --dry-run   # see what would change
bash bash/install.sh             # builds release, copies to ~/.local/bin/omlx-client,
                                 # wires the shell extension, installs the omlx-docs agent
```

Verify freshness: `ls -la ~/.local/bin/omlx-client` (timestamp must be now, not
the old install date). `omlx-client` on `PATH` is the installed copy; the
checkout's `target/release/omlx-client` is the build output.

## 2. Restart the proxy (rate limiter + request log)

The proxy is `omlx-client serve`: rate limiter adapter in-front-of-forwarding,
`/healthz`, `/stats`. Port comes from config (`serve.port` in
`~/ai_suite/configs/omlx/env.json`; currently 8082).

The `:8082` listener is supervised by the launchd job
`com.javitxy.omlx-client-serve` (`~/Library/LaunchAgents/com.javitxy.omlx-client-serve.plist`).
After reinstalling the binary, restart the job so the new binary is picked up:

```bash
launchctl bootout gui/$(id -u) ~/Library/LaunchAgents/com.javitxy.omlx-client-serve.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.javitxy.omlx-client-serve.plist
curl -s http://127.0.0.1:8082/healthz          # {"ok":true}
```

The plist passes `--request-log ~/omlx-requests.jsonl`. The
`serve` command accepts `--port N`, `--request-log PATH`, and `-h/--help`
(see `serve --help`). `--request-log` appends one JSON line per forwarded
request with fields `ts`, `status`, `model`, `wait_time_ms`, and
`prompt_tokens`/`completion_tokens` when the upstream usage block is parseable.
Bodies, headers and credentials are never logged; a failed append warns once
on stderr and never breaks serving.

## 3. Point Pi at the proxy and sync models

Pi's `omlx` provider block must use the proxy base URL, not the raw server:

```bash
OMLX_BASE_URL=http://127.0.0.1:8082/v1 bash integrations/pi/sync-models.sh
```

The script rewrites only the `providers.omlx` entry in
`~/.gentle-shell/agent/models.json`, backs up the previous file, and keeps the
discovered model list in sync with what the server actually serves (new models
appear here automatically).

## 4. Verify

```bash
omlx-client doctor      # all ok, including: serve proxy answers, pi in sync
```

Optional live proof of the request log (one request through the proxy, then
the log gets a new row):

```bash
curl -s http://127.0.0.1:8082/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"qwen4","messages":[{"role":"user","content":"say ok"}],"max_tokens":8}'
tail -1 ~/omlx-requests.jsonl
```

Restart Gentle Shell (or start a new session) so it re-reads `models.json`.

## 5. Confirm exactly one model server

After any reinstall, exactly one model server must run: the native,
launchd-supervised job `sh.brew.omlx` (`/opt/homebrew/opt/omlx/bin/omlx serve`,
`OMLX_SUPERVISED=launchd`) on `http://127.0.0.1:8000`. The `omlx-client serve`
proxy from step 2 is a loopback forwarder to `:8000`, not a second server;
never start another `omlx serve` / `omlx-server` — not on another port, not
with a `model_dir` override (it shares `~/.omlx` with the native job and
splits unified memory against it; ADR 0003).

```bash
lsof -nP -iTCP -sTCP:LISTEN | grep omlx         # exactly one model server, on :8000
curl -s http://127.0.0.1:8000/admin/api/stats    # source of truth for ceilings/watermarks; the dashboard can be stale
```

## Gotchas

- `doctor` reads the *client* config `base_url` (raw server, :8000) — that is
  correct and separate from Pi's proxy URL (:8082). Do not "fix" one to match
  the other.
- The public GitHub repo (branch `publish`, flat layout) has **no** `serve`
  command; the proxy is internal-only. Reinstalling from the internal checkout
  is the only way to get it.
- Killing the proxy loses in-memory baselines only; the request-log JSONL is
  append-only and survives restarts.
