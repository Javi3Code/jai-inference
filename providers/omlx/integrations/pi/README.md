# integrations/pi — Pi / Gentle adapter

Pi (and Gentle, which runs on top of it) keeps its provider list in a JSON file,
`~/.gentle-shell/agent/models.json`. This adapter regenerates only the `omlx`
provider block of that file from what the server is actually serving, so the
list never rots when a model is added or renamed. It is the only Pi-aware code
in this repository; everything else works with any OpenAI-compatible client
that talks to the OMLX server's own listener, on the server's own host, port
and `/v1` prefix.

```bash
bash integrations/pi/sync-models.sh --dry-run      # report, write nothing
bash integrations/pi/sync-models.sh                # update the provider block
bash integrations/pi/sync-models.sh --allow-empty  # accept an empty chat list
```

From a shell with `bash/omlx.bash` sourced, that is `omlx-sync`.

## What it guarantees

- only `providers.omlx` is rewritten; other providers and top-level keys keep
  their values and key order, and unknown fields inside the block are carried over
- curated fields of a model that still exists (`name`, or anything hand-written)
  are kept, in their original position; `contextWindow` and `maxTokens` come
  from the server's `max_model_len` (`maxTokens` clamped to `32768`); no
  model-specific cap is applied by the client or the proxy (OMLX enforces its
  own context limit internally), and none is written into this catalog
- a byte-identical result means no write at all, so repeated runs are no-ops;
  an empty discovery is refused rather than allowed to wipe the model list
  (`--allow-empty` overrides)
- the previous file is copied to `models.json.bak.<timestamp>-<microseconds>`
  before a write; the write is atomic (`mkstemp` + `fsync` + `os.replace`),
  keeps the original file mode, and follows a symlinked target; `apiKey` stays
  the dynamic lookup the file already had, so the key never lands in it in plain text

## What it refuses instead of guessing

Nothing is written on any of these paths, and the file stays byte-identical
(`sync-models: <path> was not modified`): a `models.json` that cannot be merged
safely (invalid JSON, a non-object document, a non-object `providers` key, or a
`providers.omlx` value that is not an object — `null` still means "no block yet"
and gets one); a `models.json` that cannot be read at all; an unusable model list
from the server (invalid JSON, a non-array, or a silent run — `--allow-empty`
deliberately does not cover a silent run); a model listing that fails (non-zero
exit from `omlx models --json`).

## Only chat-capable models are mirrored

An upstream entry whose `model_type` is `llm` or `vlm` (case-insensitive) is
exported, and `vlm` also gets `input: ["text", "image"]`; anything else stays
out of `providers.omlx.models` and is named on stdout instead of disappearing
silently, and an entry with no usable type is kept as-is. If filtering leaves no
usable model, the sync refuses instead of emptying the list (`--allow-empty`
overrides).

## Reasoning capability: curated, never guessed

OMLX does not advertise whether a model thinks, so the sync leaves the
`reasoning` field alone unless you wrote it — set it by hand on the entry you
care about. Request-time control lives in the CLI, not in Pi's config:
`omlx-client chat --no-thinking`, `--reasoning-effort`, `--thinking-budget`.
Pi's thinking level maps to `reasoning_effort`, which OMLX accepts but does not
validate, and the model templates read `enable_thinking` / `thinking_budget`
instead — so the level has no measurable effect on depth here. `samplingParams`
and `samplingParamsByThinkingLevel` are not emitted by the sync; set them by
hand if you want that behaviour.

## The doc subagent

`bash/install.sh` (from the parent module) also installs `agents/omlx-docs.md`
into `~/.gentle-shell/agent/agents/` and routes it in `models.json`. It writes
and updates documentation on the local model; delegate to it by name
(`omlx-docs`) with a bounded task and an `## Allowed edit surfaces` line.
Uninstall removes the agent file and its routing key.

## Configuration

| Variable | Meaning |
| --- | --- |
| `OMLX_BASE_URL` / `OMLX_API_KEY` | explicit overrides, as everywhere else |
| `OMLX_PI_MODELS_PATH` | file to update (default `~/.gentle-shell/agent/models.json`) |
| `OMLX_BIN` | the `omlx` binary (default: this checkout's release build) |

The base URL recorded in the provider comes from the same resolution the binary
uses: environment, then the client config file, then `~/.omlx/settings.json`.

## Tests

```bash
bash tests/pi-sync.sh    # deterministic: no omlx binary, no server, no network
```

The model list comes from a stub `$OMLX_BIN`, and the run lives in one
`mktemp -d` scratch directory with `HOME` pointed into it, so no run can reach a
real `models.json`. `tests/run-bash.sh` drives the real binary against the fake
upstream and covers this adapter end to end.

## Adding another integration

Give it a directory here only if the client owns a config file that has to be
kept in sync; otherwise point the client straight at the OMLX server and skip
the code.
