# smart-retrieval — Pi plugin

Exposes `smart_search` and `find_related` to Pi / Gentle Shell. It does **not** reimplement retrieval: the
pieces live in `src/`, and this plugin decides how the capability is reached and how it is configured.

## Settings

Copy `settings.example.json` to `~/.pi/agent/smart-retrieval.json` and edit. Never put an API key in it — the
key belongs in the environment (`NAN_API_KEY`), and a key field is rejected outright.

| Setting | Default | Effect |
| :--- | :--- | :--- |
| `enabled` | `true` | master switch; `false` registers nothing at all |
| `transport` | `"native"` | `native` = two Pi tools; `mcp` = one MCP server. **Never both** |
| `provider` | `"auto"` | `auto` / `nan` / `keyword` / `openai` |
| `fusion` | `"weighted"` | `weighted` / `rrf` / `gated` — the three measured in the ablation |
| `rerankDepth` | `20` | how many first-stage candidates reach the reranker |
| `topK` | `10` | results returned |
| `cachePath` | `null` | `null` keeps vectors in memory; a path persists them |
| `rerankCachePath` | `null` | rerank score cache: `null` puts it beside the embedding cache (`NAN_RERANK_CACHE_PATH` unset), a path persists the scores there, `-` / `off` keeps them in memory |
| `engramDb` | `"~/.engram/engram.db"` | read-only candidate source |
| `useEngramCandidates` | `true` | `false` means only caller-supplied candidates are ranked |
| `timeoutSeconds` | `30` | per-request timeout |
| `maxRetries` | `2` | bounded retries on 429 / 5xx |
| `embedBaseUrl` | `null` | embeddings endpoint; `null` falls back to the shared base URL, so both capabilities stay on one server |
| `embedModel` | `null` | embeddings model id; `null` keeps the module's own default |
| `embedInstruction` | `null` | query-side task instruction sent with every text embedded as a **query** (and never with a document); `null` or blank leaves it off, which is byte-identical to no instruction at all |
| `embedMaxChars` | `null` | pre-embedding text cap in **characters**, applied per text — queries included, never the rerank texts; `null` leaves it off, and `0` or a negative value also mean off. It changes what a vector represents and therefore what the embedding cache stores, so it is a measurement knob rather than a default |
| `rerankBaseUrl` | `null` | rerank endpoint; `null` falls back to the shared base URL |
| `rerankModel` | `null` | rerank model id; `null` keeps the module's own default |
| `reviewMode` | `null` | **ignored by design** — see below |

## Moving one capability

`embedBaseUrl` / `rerankBaseUrl` and their models move the embeddings stage and the rerank stage
independently, so one of them can run on a local OpenAI-compatible server while the other stays remote.
The plugin converts these four settings to `NAN_EMBED_BASE_URL`, `NAN_EMBED_MODEL`, `NAN_RERANK_BASE_URL`
and `NAN_RERANK_MODEL` in the child process environment: the settings file is what you install, the
variables are the interface the Python module reads.

```json
{
  "embedBaseUrl": "http://127.0.0.1:8000/v1",
  "embedModel": "qwen3-embedding",
  "rerankBaseUrl": null,
  "rerankModel": null
}
```

`null` emits nothing, so both capabilities fall back to the shared base URL and the module keeps its own
model defaults: a settings file with these four keys set to `null` behaves exactly like one that omits
them, which is why an untouched install keeps today's routing.

Three rules the schema enforces, because a mistake here would cost a silent fallback instead of an error:

- **No credential lives in the settings file.** There is no `embedApiKey` or `rerankApiKey`, and a
  credential-shaped *name* is refused: `apikey` squashed of case and separators anywhere in the name
  (`embedApiKey`, `embedApikey`, `embed_apikey`, `apikeyPrefix`), `token` / `secret` / `password` / `passwd`
  as a whole snake or kebab segment, or a camelCase name whose trailing word is one of those
  (`accessToken`, `dbPassword`). A limit that only *carries* the word is **not** treated as a credential —
  `maxTokens` and `tokenBudget` fail as the unknown keys they are, which is the true reason. The one
  documented residual is the singular compound: `maxToken` ends in `Token` like `accessToken` does, so it is
  refused as a credential on purpose. Keys come from the environment: the shared key, or a per-capability
  key for the half that needs a different one.
- **A URL must be `http` or `https` with a host**, and must not carry user info —
  `http://user:key@127.0.0.1:8000/v1` is a credential, so it is refused. Anything else (`ftp://`, a bare
  `host:port`, an empty string) stops the extension from loading with a message naming the setting,
  instead of surfacing later as a malformed retrieval request.
- **Moving `embedBaseUrl` or `embedModel` starts a fresh set of cached embeddings**, while moving the
  rerank endpoint invalidates nothing, because rerank produces no vectors.

## Why `transport` exists

Registering both routes exposes the same capability twice (`smart_search` and
`mcp__smart_retrieval__smart_search`), and the model then calls whichever it notices first. Pick one:

- `native` — the tools appear like built-ins. Good default.
- `mcp` — one stdio server, visible as `mcp__smart_retrieval__*`. Good when you also want `/mcp` inspection.

`enabled: false` is the clean way to turn the plugin off without uninstalling: nothing is registered and one line
says so.

## Why `reviewMode` is a no-op

The native review switch (receipt-driven development) is owned by `gentle-ai` and toggled from the desktop app —
the **Review on/off chip beside the permissions chip**, with default / this-repository / machine-wide scope. Its
state lives in provider-owned `review-mode/` directories, not in a user-editable config. A plugin that wrote
there would be inventing state, so this setting is accepted, ignored, and said out loud at load.

## Install

```bash
cp -r pi/smart-retrieval ~/.pi/agent/extensions/smart-retrieval
cp pi/smart-retrieval/settings.example.json ~/.pi/agent/smart-retrieval.json
```

Requires `python3` on PATH and this repository at a stable path (the extension resolves paths relative to its
own location, so a different working directory is fine).

## Verify

```bash
python3 tools/settings_bridge.py ~/.pi/agent/smart-retrieval.json        # prints the env mapping, or an error
python3 tools/settings_bridge.py ~/.pi/agent/smart-retrieval.json \
  --call smart_search --args '{"query":"git worktree"}'                  # one real call, no Pi needed
```

In Pi, the tools appear after the session reloads; `enabled: false` or an invalid settings file logs a clear
message instead of failing silently.
