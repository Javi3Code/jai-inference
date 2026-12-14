# integrations/pi — Pi / Gentle adapter

Pi (and Gentle, which runs on top of it) keeps its provider list in a JSON file,
`~/.gentle-shell/agent/models.json`. This adapter regenerates only the `omlx`
provider block of that file from what the server is actually serving, so the list
never rots when a model is added or renamed.

It is the only Pi-aware code in the repository. Everything else works with any
OpenAI-compatible client that talks to the OMLX server's own listener, on the
server's own host, port and `/v1` prefix.

## Use it

```bash
bash integrations/pi/sync-models.sh --dry-run   # report, write nothing
bash integrations/pi/sync-models.sh             # update the provider block
bash integrations/pi/sync-models.sh --allow-empty  # accept an empty chat list
```

From a shell with `bash/omlx.bash` sourced, that is `omlx-sync`.

## What it guarantees

- only `providers.omlx` is rewritten; other providers and top-level keys keep
  their values and key order, and unknown fields inside the block are carried over
- curated fields of a model that still exists (`name`, or anything hand-written)
  are kept, in their original position
- `contextWindow` and `maxTokens` are copied from the server's own
  `max_model_len` (`maxTokens` clamped to `32768`); the client's 300,000-token
  qwen4 cap is enforced by `omlx-client` and the proxy, never written into this
  catalog
- a byte-identical result means no write at all, so repeated runs are no-ops
- an empty discovery is refused rather than allowed to wipe the model list
  (`--allow-empty` overrides)
- the previous file is copied to `models.json.bak.<timestamp>-<microseconds>`
  before a write, with a unique name per change; a failed backup aborts first
- the write is atomic (`mkstemp` + `fsync` + `os.replace` in the target's own
  directory, then the directory itself is flushed), keeps the original
  file mode, and follows a symlinked target instead of replacing the link
- `apiKey` stays the dynamic lookup the file already had, so the key never lands
  in it in plain text

### What it refuses instead of guessing

Nothing is written on any of these paths, and the file stays byte-identical:

- a `models.json` that cannot be merged safely: invalid JSON, a non-object
  top-level document, a non-object `providers` key, or a `providers.omlx` value
  that is not an object (a string, an array, a number). That value is the user's
  data, not a stale cache, so it is reported and left alone; `null` still means
  "no block yet" and gets one
- a `models.json` that cannot be read at all (a directory, a permission problem):
  the refusal is a `sync-models:` message, never a Python traceback
- an unusable model list from the server: invalid JSON, a non-array, or a silent
  run that printed nothing. The message names the server's list, not the scratch
  file the sync wrote it to, and `--allow-empty` deliberately does not cover a
  silent run: `omlx models --json` always prints an array, an empty one
  included, so silence is a malfunction rather than an empty catalog
- a model listing that fails (non-zero exit from `omlx models --json`)

Whenever the merger refuses, the script says so plainly:

```text
sync-models: /Users/you/.gentle-shell/agent/models.json was not modified
```

The emitted `providers.omlx` block itself is unchanged by any of this: same
keys, same `api`, same `apiKey` lookup, same model entry shape.

## Only chat-capable models are mirrored

Pi can only consume a chat model, so that is all this adapter publishes: an
upstream entry whose `model_type` is `llm` or `vlm` (compared case-insensitively,
after stripping whitespace) is exported, and `vlm` also gets
`input: ["text", "image"]`.

Anything else the server serves — `audio_tts`, `embedding`, and the like — stays
out of `providers.omlx.models`. It is named on stdout instead of disappearing
silently, one line with the skipped ids and their types:

```text
sync-models: skipped non-chat models: Qwen3-TTS-12Hz-0.6B-Base-8bit (audio_tts)
```

An entry whose `model_type` carries no type at all — missing, blank (`""`,
`"   "`), or not a string — is kept as-is: it cannot be classified positively,
so the old behaviour stands. And if filtering leaves no usable model at all, the
sync refuses instead of emptying the list, with the same exit code and the same
`--allow-empty` override an empty discovery gets (the message text names the
non-chat case, it is not identical). `--allow-empty` is the deliberate override,
and it reaches the merger from the documented entry point:

```bash
bash integrations/pi/sync-models.sh --allow-empty
```

## Reasoning capability: curated, never guessed

Pi records `reasoning` per model, and the sync leaves it alone unless you wrote
it. That is deliberate: OMLX does not advertise whether a model thinks. Checked
`/admin/api/models/<id>/settings` — it carries sampling and offload knobs, no
capability field — so deriving `reasoning: true` from the server would be
guesswork.

Set it by hand on the entry you care about:

```json
{ "id": "your-model-id", "name": "your-model-id", "reasoning": true }
```

The sync keeps that field (and its position) as long as the model still exists.

Request-time control lives in the CLI, not in Pi's config: `omlx-client chat
--no-thinking`, `--reasoning-effort`, `--thinking-budget`. Those change what our
client sends; they do not change what Pi sends.

## Thinking levels do not reach OMLX

Pi maps its thinking level to `reasoning_effort` for `openai-completions`
providers. On OMLX that parameter is accepted but not validated — a request with
`"reasoning_effort": "banana"` returns 200 — and the model's own template reads
`enable_thinking` and `thinking_budget`, not an effort level. So Pi's level has
no measurable effect on depth here, and this adapter does not pretend otherwise.

What does control depth, from a terminal:

```bash
omlx-client chat --no-thinking "..."            # enable_thinking = false
omlx-client chat --thinking-budget 512 "..."    # explicit token budget
```

Pi does support `samplingParams` and `samplingParamsByThinkingLevel` per model
for this API, which would let a thinking level change temperature or top_p. The
server exposes no authoritative sampling profile to copy, so the sync does not
emit them: set them by hand if you want that behaviour, instead of inheriting
numbers this adapter invented.

## The doc subagent

`bash/install.sh` also installs `agents/omlx-docs.md` into
`~/.gentle-shell/agent/agents/` and routes it in `models.json`:

```json
"omlx-docs": { "model": "omlx/<first served model>", "thinking": "low" }
```

It writes and updates documentation — README sections, module docs, docstrings —
on the local model, so the cost is electricity instead of tokens. Its prompt is
mostly prohibitions, because that is what makes a doc agent useful: never invent a
flag, never restructure code, never touch tests, always grep a command before
writing it down.

Delegate to it by name (`omlx-docs`) with a bounded task and an
`## Allowed edit surfaces` line. It is a writer, so it needs both. It appears in
the harness immediately after install, no restart.

Uninstall removes the agent file and its routing key, leaving other agents alone.

## Configuration

| Variable | Meaning |
| --- | --- |
| `OMLX_BASE_URL` / `OMLX_API_KEY` | explicit overrides, as everywhere else |
| `OMLX_PI_MODELS_PATH` | file to update (default `~/.gentle-shell/agent/models.json`) |
| `OMLX_BIN` | the `omlx` binary (default: this checkout's release build) |

The base URL recorded in the provider comes from the same resolution the binary
uses: environment, then `~/ai_suite/configs/omlx/env.json`, then
`~/.omlx/settings.json`.

## Tests

Two suites cover this adapter, and only one of them needs anything built.

### The deterministic suite

```bash
bash tests/pi-sync.sh
```

This is the command to run after touching `sync-models.sh` or
`merge_models.py`. It needs no `omlx` binary, no server and no network: the
model list comes from a stub `$OMLX_BIN` that prints a fixture, which is the
documented injection point of the script. The whole run lives in one
`mktemp -d` scratch directory, and `HOME` and `OMLX_SETTINGS_PATH` point inside
it, so no run can reach `~/.gentle-shell/agent/models.json` or
`~/.omlx/settings.json`. It proves, test by test:

- other providers and unknown top-level keys keep their value and key order,
  and only `providers.omlx` moves
- the block keeps curated model fields and their position, mirrors `llm`/`vlm`
  served models, and invents no context window
- a second run is a byte-identical no-op with no second backup
- the backup holds the previous bytes and the file mode is kept
- `--dry-run` writes nothing and creates no backup
- an empty discovery is refused, and `--allow-empty` writes the empty list
- an all-non-chat discovery is refused, and `--allow-empty` writes the empty list
- a broken, silent or non-array model list is refused, the message names the
  server's list, and no scratch path leaks into it
- a failing model listing leaves the file intact
- a malformed `models.json`, a non-object document and a non-object
  `providers.omlx` are refused byte-identically, with no backup created
- an unreadable target is refused without a Python traceback
- `--help` prints the whole header (`Single-server invariant` included) and no
  shell code
- the write puts its temporary file beside the target and renames it into
  place, and a failing flush or a failing rename leaves the original bytes and
  no temporary file behind

It imports `merge_models.py` in-process for the last three checks, because a
failure between `fsync` and `os.replace` cannot be provoked through file
permissions.

### The integration suite

`tests/run-bash.sh` drives the real binary against the fake upstream that
`tests/run.sh` starts, so it needs both built or running. It covers this adapter
end to end alongside the bash extension: provider isolation, curated-name
preservation, no-op idempotence, unique backups, mode and symlink handling,
refusal on empty discovery, skipping non-chat models, the `--allow-empty`
override, cleanup on failure and on interrupts, and a silent stderr on success.

## Adding another integration

Give it a directory here only if the client owns a config file that has to be
kept in sync. Otherwise point the client straight at the OMLX server's own
host, port and `/v1` prefix, and skip the code.
