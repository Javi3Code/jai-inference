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
- a byte-identical result means no write at all, so repeated runs are no-ops
- an empty discovery is refused rather than allowed to wipe the model list
  (`--allow-empty` overrides)
- the previous file is copied to `models.json.bak.<timestamp>-<microseconds>`
  before a write, with a unique name per change; a failed backup aborts first
- the write is atomic (`mkstemp` + `fsync` + `os.replace`), keeps the original
  file mode, and follows a symlinked target instead of replacing the link
- `apiKey` stays the dynamic lookup the file already had, so the key never lands
  in it in plain text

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

`tests/run-bash.sh` covers this adapter: provider isolation, curated-name
preservation, no-op idempotence, unique backups, mode and symlink handling,
refusal on empty discovery, skipping non-chat models, the `--allow-empty`
override end to end, cleanup on failure and on interrupts, and a silent stderr on
success. It runs with no server and no network.

## Adding another integration

Give it a directory here only if the client owns a config file that has to be
kept in sync. Otherwise point the client straight at the OMLX server's own
host, port and `/v1` prefix, and skip the code.
