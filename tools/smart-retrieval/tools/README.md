# Smart Retrieval MCP Server

Standalone MCP server for semantic enhancement of Engram memory search.

## How to run manually
Run the server in your terminal:
`python3 tools/smart_retrieval_mcp.py`

Then pipe JSON-RPC requests via stdin:
`echo '{"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}' | python3 tools/smart_retrieval_mcp.py`

## Registration in Pi
Add the following to your `~/.pi/agent/mcp.json`:

```json
{
  "mcpServers": {
    "smart_retrieval": {
      "command": "python3",
      "args": ["/absolute/path/to/tools/smart_retrieval_mcp.py"],
      "env": {
        "NAN_API_KEY": "${NAN_API_KEY}"
      },
      "exposure": "direct",
      "timeout": 120,
      "description": "Semantic search and related-memory discovery over Engram memory."
    }
  }
}
```

The top-level key is `mcpServers`, not `mcp.servers`; Pi reads user-level servers from `~/.pi/agent/mcp.json`
and project servers from `.pi/mcp.json` (project trust required). `${NAN_API_KEY}` is substituted from the
environment by Pi — never paste a real key into the file.

Alternatively, from a shell: `pi mcp add smart_retrieval -- python3 /absolute/path/to/tools/smart_retrieval_mcp.py`.
Tools then appear to the model as `mcp__smart_retrieval__smart_search` and `mcp__smart_retrieval__find_related`.

## Where each capability points
`embed` and `rerank` are resolved independently — base URL, credential and model, first match wins — and
the server reads them from the environment it inherits, so the registration above needs no new `env`
entry:

| Variable | Falls back to | Meaning |
|---|---|---|
| `NAN_EMBED_BASE_URL` | `NAN_BASE_URL` → `https://api.nan.builders/v1` | embeddings endpoint |
| `NAN_EMBED_API_KEY` | `NAN_API_KEY` | embeddings credential |
| `NAN_EMBED_MODEL` | `qwen3-embedding` | embeddings model |
| `NAN_EMBED_INSTRUCTION` | unset → off | query-side task instruction: `Instruct: <instruction>` + `Query: <text>` on texts embedded as a query, never on documents. The plugin setting `embedInstruction` sets it |
| `NAN_EMBED_MAX_CHARS` | unset → off | pre-embedding text cap, in **characters**, applied per text (queries included, never the rerank texts): a prefix of each text. Unset, blank, `0` or a negative value means off. It changes what a vector represents and therefore what the embedding cache stores, so it is a measurement knob, off unless configured. The plugin setting `embedMaxChars` sets it |
| `NAN_RERANK_BASE_URL` | `NAN_BASE_URL` → `https://api.nan.builders/v1` | rerank endpoint |
| `NAN_RERANK_API_KEY` | `NAN_API_KEY` | rerank credential |
| `NAN_RERANK_MODEL` | `rerank` | rerank model |

Local embeddings, remote rerank:

```bash
export NAN_BASE_URL="https://api.nan.builders/v1"          # what rerank falls back to
export NAN_EMBED_BASE_URL="http://127.0.0.1:8000/v1"        # embeddings: the local server
export NAN_EMBED_MODEL="qwen3-embedding"
export NAN_EMBED_API_KEY="<whatever key your local server expects>"
export NAN_RERANK_API_KEY="$(security find-generic-password -s NAN_KEY -w)"
```

With only `NAN_BASE_URL` + `NAN_API_KEY` set, both capabilities use that single endpoint and that single
key — the historical behaviour. `NAN_TIMEOUT`, `NAN_MAX_RETRIES` and `NAN_MAX_RETRY_WAIT` stay shared.

### From a plugin settings file
Nothing above has to be exported by hand when the capability is reached through the plugin: its settings
file carries the same split, and `tools/settings_bridge.py` converts one key to one variable, so the two
capabilities move independently. `embedBaseUrl`, `embedModel`, `rerankBaseUrl` and `rerankModel` are the
four endpoint variables in this table; the knobs that act on those same two paths — `rerankCachePath`,
`embedInstruction`, `embedMaxChars` — are converted beside them, each to its own variable, and `cachePath`,
`telemetryPath`, `engramDb` and the retrieval knobs have always been there. The bridge's `MAPPING` is the
whole list and the single conversion, so the two routes cannot drift. `null` means "emit nothing",
so the capability falls back exactly as if the variable were unset.

The bridge refuses what does not belong in a settings file. A **credential-shaped name** is rejected, and the
test is shape, not meaning:

- `apikey` squashed of case and separators, **anywhere** in the name: `api_key`, `api-key`, `apikey`,
  `embedApiKey`, `embedApikey`, `embed-apikey`, `apikeyPrefix`, `NAN_EMBED_API_KEY`.
- `token`, `secret`, `password` or `passwd` as a whole snake/kebab segment: `embed_token`, `db_password`.
- a camelCase name whose **trailing** word is `Key`, `Token`, `Secret`, `Password` or `Passwd`:
  `embedApiKey`, `accessToken`, `dbPassword`.

A limit is not a secret, so a name that only *carries* the word — a prefix or an inflection — is not refused
as a credential: `maxTokens`, `tokenBudget`, `tokensPerMinute`, `keychainPath`, `monkey` all fail as the
unknown keys they are, which is the true reason. One residual is documented rather than hidden: the
**singular** compound `maxToken` ends in `Token` exactly like `accessToken` does, no shape separates a limit
from a secret, and a list of quantity prefixes would be an allow-list that never ends — so it is refused as
a credential, on purpose, and `tools/test_plugin_settings.py` pins that.

A URL must also be `http(s)` with a host and must not carry user info. Both refusals exit non-zero with a
`Validation Error` naming the setting, which the plugin reports instead of loading on defaults.

A value must also be the **type its key declares**. A JSON `true`/`false` is refused wherever an integer
is expected — `rerankDepth`, `topK`, `telemetryMaxBytes`, `timeoutSeconds`, `maxRetries`,
`embedMaxChars` — because `isinstance(True, int)` is true in Python: accepting it printed
`NAN_RERANK_DEPTH=true`, and the MCP parses that line with `int()`, so a settings file advertised as valid
crashed the tool on its first call. It now fails at load time with `must be an integer, got a boolean`.
And a string value must stay on one line: the bridge prints one `KEY=value` line per variable and the
plugin builds the child environment by splitting that output on newlines, so a value carrying a line break
or a NUL would inject another variable — including a credential — past every name check. `urlparse` strips
line breaks before parsing, so the endpoint keys are covered by the same rule.

## Embedding cache
Embeddings are content-addressed (SHA-256 of the provider fingerprint + text) and persist across processes. The fingerprint covers everything that changes the vector space — provider, embed model and embed base URL — so changing `NAN_EMBED_MODEL` or `NAN_EMBED_BASE_URL` starts a fresh set of entries instead of reusing vectors from the old model, while changing the rerank endpoint or model leaves every stored vector valid, because rerank produces no vectors; nothing can go stale, and no TTL is needed. With `NAN_CACHE_PATH` unset the server keeps them at `~/.engram/smart-retrieval/embeddings.json` (the same state directory telemetry uses); set `NAN_CACHE_PATH=/some/file.json` to put them elsewhere, or to `-` / `off` to disable the disk cache entirely so the store is in-memory only for that process. Saves are atomic (written aside and renamed into place) and never raise, so a concurrent reader never sees a truncated file; a missing parent directory is created, and an unreadable or corrupt cache file is treated as empty, so a damaged cache costs one re-embedding instead of a failed search.

## Rerank score cache
Rerank scores are cached the same way, because the rerank is one request per query and used to be paid on every call: telemetry showed a median of 7 s for `find_related` and one observation queried eight times, re-reranked each time. The key is a SHA-256 of the provider's **rerank** fingerprint plus the query text and every document's content — the rerank fingerprint is a separate statement from the embedding one (provider, rerank model, rerank endpoint), so a cache hit is quality-neutral by construction: it can only remove the latency, never change a number, and the scores come back as the endpoint's own floats in the endpoint's own order. No credential is part of the key or the file. Because the two capabilities resolve independently, moving the rerank endpoint or model starts a fresh set of scores and leaves the vectors alone, and moving the embed endpoint leaves the scores alone.

With `NAN_RERANK_CACHE_PATH` unset the cache is the embedding cache's sibling — `~/.engram/smart-retrieval/rerank.json` by default, in memory when `NAN_CACHE_PATH` is `-`/`off` or when the library was given an in-memory store; set `NAN_RERANK_CACHE_PATH=/some/scores.json` to put it elsewhere, or to `-` / `off` to disable the disk cache for scores only. It obeys the same contract as the embedding cache: one JSON file, content-addressed keys, atomic save, nothing raises, and an unreadable or corrupt file is an empty cache that costs one request instead of a failed search.

The plugin setting `rerankCachePath` sets that variable, next to `cachePath` for the embeddings (`tools/settings_bridge.py` is the single mapping). `null` — what `settings.example.json` ships — emits nothing, so an untouched install behaves as if the variable were unset and the scores stay beside the embedding cache; a path emits `NAN_RERANK_CACHE_PATH=<path>` verbatim, and `-` / `off` still mean in memory. It is a filesystem path, so it is never put through the URL validator, and it is not a secret, so the credential detector leaves it alone.

## Verification
Once registered, check it inside a Pi session using the `/mcp` command.

## Agentic end-to-end check
`tools/e2e_agentic.py` proves the retrieval stack works when an agent drives it, not only when a tool is called
by hand. A tool-calling model is offered `smart_search` and `find_related` as function definitions, read from
this server's own `tools/list` so the schemas cannot drift; whatever it chooses is executed over this same
stdio server, spawned with the harness environment. The result is fed back and the loop continues until the
model answers or the step bound is reached, so a pass means three things at once: the model chose a tool, the
call succeeded, and the answer came after the model saw the result. Stdlib only, no optional dependency:

```bash
export AGENT_BASE_URL="http://127.0.0.1:8080/v1"   # any OpenAI-compatible chat endpoint
export AGENT_MODEL="<tool-calling model id>"
python3 tools/e2e_agentic.py
```

Everything is configuration, and nothing in the harness names an endpoint, a model or a host:

| Variable | Meaning |
|---|---|
| `AGENT_BASE_URL` | base URL of an OpenAI-compatible chat endpoint (required) |
| `AGENT_MODEL` | model id that supports tool calling (required) |
| `AGENT_API_KEY` | bearer token for that endpoint (optional; a local server may not need one) |
| `AGENT_MAX_STEPS` | tool-calling rounds allowed (default 8) |
| `AGENT_TIMEOUT` | per-request timeout in seconds (default 120) |
| `AGENT_PROMPT` | the user turn handed to the model (an agnostic default exists) |
| `AGENT_MCP_SERVER` | stdio MCP server script (default: this server, next to the harness) |

The retrieval side needs no new variable: the server is spawned with the harness environment and resolves its
own embed and rerank endpoint, credential and model exactly as it does under any client, so the configuration
you already use is what the agent's tool calls exercise.

Exit contract — the only thing a caller should branch on:

| Code | Meaning |
|---|---|
| 0 | a tool was called, every call succeeded, and the answer followed |
| 2 | missing or unusable configuration: skipped, nothing was attempted |
| 3 | the model answered without choosing a tool |
| 4 | a tool call failed (transport, JSON-RPC error or tool-level error) |
| 5 | the model kept calling tools past `AGENT_MAX_STEPS` |
| 6 | the chat endpoint failed, or the model produced no final answer |

Add `--json` for the same outcome as one JSON document — status, exit code, per-step and per-call records, the
retrieval providers the result rows named, and notes — instead of the human transcript. The harness also reports
which retrieval path answered: rows that all name `keyword` mean the semantic layer never ran, usually a missing
embed credential or an unreachable embed endpoint, and rows carrying a `degraded_reason` are reported the same
way. A pass with that note is a pass of the loop, not of the composition.

`tools/test_e2e_agentic.py` covers the harness offline: a local fake chat server scripts the model's turns, and
the retrieval side runs with the keyword provider and the disk cache disabled, so no test reaches a network or
needs a key.

```bash
python3 -m pytest tools/test_e2e_agentic.py -q
```

## Fallback Story
- If no embed credential is available (`NAN_EMBED_API_KEY` or `NAN_API_KEY`), it falls back to `KeywordProvider` automatically.
- An unreachable embed endpoint still returns keyword-ranked rows with a `degraded_reason`, and the server keeps serving.
- If `src/sources.py` or the Engram DB is missing, `smart_search` returns an actionable error message instead of failing silently.
