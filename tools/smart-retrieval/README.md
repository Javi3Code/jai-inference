# smart-retrieval

Semantic retrieval for any memory store — embeddings + rerank over candidate lists you already have, with a zero-dependency fallback. Ships working against Engram; the provider is a setting, not a requirement.

[![Python 3.11+](https://img.shields.io/badge/python-3.11+-blue.svg)](https://www.python.org/downloads/)
[![Zero required deps](https://img.shields.io/badge/deps-zero-green.svg)](pyproject.toml)
[![Optional NaN provider](https://img.shields.io/badge/provider-nan-orange.svg)](https://nan.builders)
[![Tests](https://img.shields.io/badge/tests-passing-brightgreen.svg)](tests/)

## At a glance

| | The number | Record |
| :--- | :--- | :--- |
| **Shipped configuration** | recall@1 **0.620** with the query instruction, **0.467** without it — no extra request, no extra latency | [§6](docs/benchmark.md#6-third-measurement-embedding-variants-and-what-the-instruction-buys) |
| **The instruction end to end** | with the reranker in the loop it is worth **+0.020** recall@1, not +0.153: the reranker absorbs it. Paraphrase recall@5 **+0.120** | [§7](docs/benchmark.md#7-fourth-measurement-the-instruction-end-to-end-and-what-the-reranker-absorbs) |
| **Embedder size** | larger **7.9 s** vs smaller **1.4 s** to embed 20 documents / 8 227 words — **5.6x** for **+0.027** recall@1 | [§6](docs/benchmark.md#6-third-measurement-embedding-variants-and-what-the-instruction-buys) |
| **Paraphrase recall@5** | keyword **0.040** → **0.840**, overall recall@1 **0.420** → **0.660** | [Benchmarks](#benchmarks) |
| **Local embedder** | p50 **469 ms** vs **919 ms**, p95 **4.2 s** vs **11.1 s**; quality a wash | [§4](docs/benchmark.md#4-first-measurement-one-run) |
| **Rerank cache** | a repeat ask over the same candidates costs **0** requests instead of 1, and the cold ask is the slow one — **7 s** median, **18.9 s** max | [§7](docs/benchmark.md#8-the-ablation-record-error-bars-cache-and-two-retractions) |
| **Cache keys** | embed cache: endpoint + model; rerank cache adds the query and every document — moving one leaves the other valid | [Settings](#settings) |
| **Tests** | **253** in the suite; the fallback path needs no key | [Tests](#tests) |

## Why

Keyword search misses semantic connections: "proveedor inference" won't find "configurar modelo NaN", and no
word in common means no result at all. This module layers on top of keyword results, scores them semantically
and re-ranks — it never replaces Engram, it enhances it where keyword falls short.

## Features

| Method | Signature | Yields |
|---|---|---|
| `smart_search` | `smart_search(query, keyword_results=None, top_k=10)` | your candidates reordered, each with `id`, `title`, `content`, `keyword_score`, `semantic_score`, `rerank_score`, `fusion_score`, `hybrid_score`, `provider`, `tier`, plus `degraded_reason` when the semantic provider was lost |
| `find_related` | `find_related(obs_id, content=None, corpus=None, top_k=5)` | `[{"id", "title", "similarity"}, ...]` sorted by semantic closeness |

**When to use:**
- `smart_search`: Use *after* `mem_search` on a broad or ambiguous topic, or when `mem_search` returned too many plausible hits. For the first stage, pass **3-8 distinctive terms** (not a sentence) to avoid noise.
- `find_related`: with a semantic provider available, give it an `obs_id` and it resolves the observation and its candidate pool from Engram itself, so it is useful exactly when you do *not* have candidates in hand. Pass `content` or `corpus` to supply your own instead — fetching then covers only what is missing. An empty result means no semantic provider, an unknown observation, no candidates, or a failed Engram read or provider call — it is not proof that nothing related exists.

`tier` is `smart`, `soft`, `weak` or `keyword`. The first three are **relative to the query**: a z-score plus
top-1 margin computed over that result set (`src/tiering.py`), not fixed cuts — `smart` means "clear outlier
here", not "good in absolute terms", and a two-row result set collapses to `weak`. `keyword` means the
fallback ran. Scores are equally local: `hybrid_score` is not comparable across queries, and on the keyword
path it is a raw term-match count (0..8), not a similarity.

Graceful degradation to keyword-only results when NaN is unavailable — no errors, no crashes.

## How it fits together

Engram owns the memories; this module owns the ranking. Nothing is duplicated: the pieces below are separate
files with separate tests, and the plugin only decides how the capability is reached.

```mermaid
flowchart LR
    Q([agent query]) --> SS{smart_search}
    SS -->|candidates passed in| CAND[mem_search results]
    SS -->|nothing passed in| DB[(Engram store<br/>~/.engram/engram.db<br/>read-only)]
    DB --> CAND
    CAND --> STORE[EmbeddingStore<br/>content-hash cache<br/>corpus embedded once]
    STORE --> COS[cosine query vs docs]
    STORE --> RRK[rerank top-N<br/>default 20]
    COS --> FUSE[Fusion<br/>weighted · rrf · gated]
    RRK --> FUSE
    FUSE --> TIER[Tiering<br/>per-query z-score + margin]
    TIER --> OUT([ranked results<br/>smart · soft · weak])

    subgraph fallback [never fails]
        KW[KeywordProvider<br/>pure stdlib, 0.1 ms]
    end
    SS -.->|no key, no network,<br/>or any provider error| KW
    KW --> OUT
```

Measured effect of that ranking step, same candidate pool and same queries (75 queries, 70 memories):

```mermaid
flowchart LR
    A["paraphrase recall@5<br/>keyword 0.040"] -->|"+0.80"| B["0.840"]
    C["overall recall@1<br/>keyword 0.420"] -->|"+0.240 ± 0.097"| D["0.660"]
    E["Engram alone<br/>0.433 recall@1"] -->|"+0.067 with our pipeline"| F["0.500"]
    style A fill:#3f1d1d,stroke:#b91c1c,color:#fecaca
    style B fill:#14321f,stroke:#16a34a,color:#bbf7d0
    style C fill:#3f1d1d,stroke:#b91c1c,color:#fecaca
    style D fill:#14321f,stroke:#16a34a,color:#bbf7d0
    style E fill:#3f2f14,stroke:#d97706,color:#fde68a
    style F fill:#14321f,stroke:#16a34a,color:#bbf7d0
```

Read it as *what changes*, not as a ranking of parts: every route is shipped and selectable. Which one to use,
the 72% first-stage ceiling behind those numbers, and the error bars are in [Benchmarks](#benchmarks).

## What this improves, and what it opens

**The improvement in one line:** you can ask by meaning instead of by keyword, so the memories that share no
words with your question stop being invisible.

| You ask | Engram / keyword finds | With this module |
| :--- | :--- | :--- |
| "how do I wire up the credentials for the semantic service" | nothing — no word in common | the memory about setting `NAN_API_KEY` |
| "keep several lines of work alive without disturbing the checkout" | nothing | the memory about `git worktree` |
| "git worktree management" | already correct | still correct, with better neighbours |

On 75 queries, and without the lexical class regressing: numbers, intervals and caveats in
[Benchmarks](#benchmarks).

### The paths this opens

- **Ask the question you actually have**, in your own words and in either language, instead of guessing the
  words the note used.
- **`find_related(id)` is a capability Engram does not have.** Point it at a memory you are reading and it
  surfaces the ones you forgot you wrote.
- **Swap any part, keep the rest.** Provider (NaN / OpenAI-compatible / keyword), fusion (weighted / RRF /
  gated), rerank depth, cache location. They are separate files with separate tests, not one monolith.
- **Measure your own corpus.** `bench/` runs an ablation in one command against Engram's own engine, so "is this
  worth it for my memories" is a question with a number instead of an opinion.
- **Enable it however you work.** A Pi plugin with `enabled` and `transport` flags, a plain MCP server, or the
  library imported directly. Zero required dependencies on every route.
- **Not locked to one vendor.** NaN is the default because its embeddings and rerank are unmetered, but any
  OpenAI-compatible endpoint works.
- **A place to land later.** Engram's schema already reserves `observations.embedding`; when its own vector
  search ships, these pieces plug into that column instead of a side cache.

### What it deliberately does not do

No vector database, no ANN index, no daemon, no required dependency: at tens of thousands of memories a linear
cosine scan is exact and fast enough, and infrastructure would trade a 0.1 ms fallback for a service to operate.
It does not replace Engram either — Engram keeps the memories, this only reorders the candidates it is given.

## Install

```bash
cd smart-retrieval             # this repository
pip install -e .              # core module — the keyword fallback needs nothing else
pip install -e ".[nan]"       # optional: the openai SDK, only if you want OpenAIProvider
pip install -e ".[dev]"       # optional: pytest, to run the suite
```

No mandatory dependencies. The fallback path is pure standard library.

## Quick start

```python
from smart_retrieval import SmartRetrieval

retriever = SmartRetrieval()          # NaN if NAN_API_KEY is set, else keyword — no network on construction

# 1. Rank candidates you already have (from Engram or anywhere else).
results = retriever.smart_search(
    "como configurar modelo NaN",
    keyword_results=mem_search("como configurar modelo NaN"),   # your Engram call
    top_k=10,
)
for r in results:
    print(r["tier"], round(r["hybrid_score"], 3), r["title"])

# 2. Discover memories related to one you are reading.
obs = mem_get_observation(42)
related = retriever.find_related(42, content=obs["content"], corpus=my_corpus, top_k=5)
```

These are library calls: they rank what you hand them and fetch nothing themselves — the Engram reads
described below happen on the tool path (`run_smart_search` / `run_find_related`), which resolves what the
caller leaves out. `smart_search` reorders candidates: pass them from `mem_search`, or omit `keyword_results`
— it then reads Engram's candidate pool read-only, unless that is disabled in settings. `find_related` is the
reverse: given only an `obs_id` it resolves the observation and builds its candidate pool from Engram itself,
while explicit `content` or `corpus` are used as-is and only what is missing is fetched.

At call time nothing raises. `find_related` degrades to `[]` on a failed Engram read or provider call — logged,
and marked degraded in telemetry. `smart_search` reacts differently by failure: an unavailable store returns an
error string; a failed read returns `[]` with the event marked degraded; a provider failure returns
keyword-ordered rows plus `degraded_reason` — the full result contract still holds. Configuration errors are
different and fail fast on purpose (`NAN_FUSION=bogus` exits with a `ValueError` instead of running on
defaults). And an empty `find_related` result is not proof that nothing related exists.

To skip Engram plumbing entirely, `EngramSource` reads `~/.engram/engram.db` read-only:

```python
from sources import EngramSource
candidates = EngramSource().candidates("modelo NaN", top_k=40)   # [] if the DB is absent or unreadable
```

## Settings

| Env variable | Default | Meaning |
|---|---|---|
| `NAN_API_KEY` | unset | shared key (`sk-…`), used by whichever capability has no key of its own. Without an embed key the module runs on the keyword fallback |
| `NAN_BASE_URL` | `https://api.nan.builders/v1` | shared OpenAI-compatible base URL, used by whichever capability has no URL of its own |
| `NAN_EMBED_BASE_URL` | falls back to `NAN_BASE_URL` | embeddings endpoint — point it at any OpenAI-compatible server to move embeddings alone |
| `NAN_EMBED_API_KEY` | falls back to `NAN_API_KEY` | credential for the embeddings endpoint |
| `NAN_EMBED_MODEL` | `qwen3-embedding` | embeddings model (4096 dims, unmetered) |
| `NAN_EMBED_INSTRUCTION` | unset | the query-side task instruction: prefix every text embedded as a **query** (`Instruct: <instruction>` then `Query: <text>`, the format instruction-aware models document). Unset or blank means off; documents never carry it; the cache keys on the text actually sent, so setting it is a miss, and the plugin setting `embedInstruction` sets this variable |
| `NAN_EMBED_MAX_CHARS` | unset → off | the pre-embedding text cap, in **characters** (Unicode code points), applied per text: a prefix of each text sent to the embedder, **queries included**, never the rerank texts and never the batch total. Unset, blank, `0` or a negative value means off, so an untouched run sends exactly what it sent before. It is a measurement knob, not a default: when it bites it changes the text the endpoint saw, therefore what the vector represents, therefore the cache key — so turning it on is a cache miss and comparing two limits compares two vector spaces. The plugin setting `embedMaxChars` (an integer; `null` emits nothing) sets this variable |
| `NAN_EMBED_BASE_URL_B` | unset | **benchmark only**: second embeddings endpoint for the A/B (`--embed-base-url-b`). The provider never reads it |
| `NAN_EMBED_MODEL_B` | unset | **benchmark only**: embeddings model for that second endpoint (`--embed-model-b`) |
| `NAN_EMBED_API_KEY_B` | falls back to the embed key | **benchmark only**: credential for that second endpoint |
| `NAN_RERANK_BASE_URL` | falls back to `NAN_BASE_URL` | rerank endpoint |
| `NAN_RERANK_API_KEY` | falls back to `NAN_API_KEY` | credential for the rerank endpoint |
| `NAN_RERANK_MODEL` | `rerank` | rerank model (Qwen3-Reranker-8B, unmetered) |
| `NAN_RERANK_CACHE_PATH` | beside the embedding cache | rerank score cache: scores are keyed by rerank endpoint, rerank model, query text and every document's content, so the same query over the same candidates costs no request and returns the same numbers. Unset puts it in the embedding cache's directory (`~/.engram/smart-retrieval/rerank.json` when `NAN_CACHE_PATH` is the default one), in memory when that cache is in memory; `-` or `off` disables the disk cache too. The plugin setting `rerankCachePath` sets this variable, so the cache is movable from a settings file, not only from the environment |
| `NAN_TIMEOUT` | `30` | per-request timeout, seconds |
| `NAN_TELEMETRY_PATH` | unset | **opt-in** runtime telemetry: set a JSONL path and every tool call appends one event (see below) |
| `NAN_TELEMETRY_MAX_BYTES` | `1048576` | rotate the live telemetry log to a dated sibling past this size |
| `NAN_MAX_RETRIES` | `2` | bounded retries on 429 / 5xx, honouring `Retry-After` |
| `NAN_MAX_RETRY_WAIT` | `5` | cap, seconds, on a single retry wait |
| `OPENAI_API_KEY` | unset | any OpenAI-compatible provider |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | OpenAIProvider base URL |
| `OPENAI_EMBED_MODEL` | `text-embedding-3-small` | OpenAIProvider embeddings model |
| `OPENAI_TIMEOUT` | `30` | OpenAIProvider per-request timeout |

> NaN's embeddings and rerank consume **zero credits** (unmetered) — the semantic layer is free to run.

### Embeddings locally, rerank on NaN

Each capability resolves its own endpoint, credential and model, first match wins, so embeddings can run
on a local OpenAI-compatible server while rerank stays remote — no code change, and no default moves:

```bash
# Embeddings: the local server (any OpenAI-compatible /v1)
export NAN_EMBED_BASE_URL="http://localhost:<port>/v1"
export NAN_EMBED_MODEL="qwen3-embedding"
export NAN_EMBED_API_KEY="<whatever key your local server expects>"

# Rerank: stays on NaN
export NAN_RERANK_BASE_URL="https://api.nan.builders/v1"
export NAN_RERANK_MODEL="rerank"
export NAN_RERANK_API_KEY="$(security find-generic-password -s NAN_KEY -w)"
```

`NAN_TIMEOUT`, `NAN_MAX_RETRIES` and `NAN_MAX_RETRY_WAIT` stay shared by both. The embedding cache follows
the endpoint that actually produces the vectors: changing `NAN_EMBED_BASE_URL` or `NAN_EMBED_MODEL` starts
a fresh set of entries, while changing the rerank endpoint leaves every stored vector valid. The rerank score
cache follows the rerank endpoint the other way round: it is keyed on the rerank endpoint, the rerank model,
the query text and every document's content, so moving the **rerank** endpoint starts a fresh set of scores
(the first ask is paid again, and the answer cannot differ) while moving the embed endpoint leaves them
valid. The embed credential is what makes the provider usable at all: a configuration with only a rerank key
cannot embed, so it runs the keyword fallback instead of failing on every call.

### The same move from the plugin settings file

When the capability is reached through the plugin, the split is installed in its settings file instead of
a shell profile. `embedBaseUrl`, `embedModel`, `rerankBaseUrl` and `rerankModel` (camelCase, `null` =
fall back to the shared endpoint and the module default) are converted by `tools/settings_bridge.py`, one
variable each: the embed pair becomes the two `NAN_EMBED_*` endpoint variables and the rerank pair the two
`NAN_RERANK_*` ones, which is what makes the two capabilities move independently. Those four are no longer
the whole file: the keys that act on those same two paths (`rerankCachePath`, `embedInstruction`,
`embedMaxChars`) are converted beside them, each to its own variable, and `tools/README.md` lists the
mapping. The bridge is the single schema and the single conversion, so both routes cannot drift apart. An
invalid endpoint — not `http(s)`, no host, or carrying user info as a credential — is refused at load time
with a `Validation Error` naming the setting, and so is a wrong type: a JSON `true`/`false` is not an
integer for `rerankDepth` or `topK`, and a value that spans lines is refused because the bridge prints one
`KEY=value` line per variable. No credential belongs in the file at all: a credential-shaped key is
rejected, keys come from the environment.

### Loading the key from the OS keychain

```bash
export NAN_API_KEY="$(security find-generic-password -s NAN_KEY -w)"
```

The module only ever reads these variables from the environment; it never touches the keychain itself and
never reads a credential from a settings file. A timeout is always set, because a hang is not graceful
degradation.

## Graceful degradation

| Situation | `smart_search` | `find_related` |
|---|---|---|
| NaN available | candidates reordered by fusion, tiers from the score distribution | related memories with similarity; given only an `obs_id`, it resolves the observation and its pool from Engram itself |
| NaN unavailable | keyword order, `tier="keyword"`, `degraded_reason="no_semantic_provider"`, no network | `[]` — semantic-only, so the task is deferred, nothing is fetched, no error |
| provider errors / 429 after retries | keyword order plus `degraded_reason`; the full result contract still holds | `[]` plus `degraded_reason="provider_error"` and one logged line |
| no candidates / no content | `[]` | it fetches what is missing when given an `obs_id`; `[]` if the observation is unknown or the pool comes back empty — an empty result, never an error |
| Engram store unavailable or unreadable | an error string, returned by the tool | `[]` plus `degraded_reason="engram_unavailable"` and one logged line |
| Engram read fails (schema drift, corrupted store) | `[]` plus `degraded_reason="engram_read_failed"` and one logged line | `[]` plus `degraded_reason="engram_read_failed"` and one logged line |

Getting keyword results because no semantic provider could be reached is a **degradation and says so**.
Asking for them on purpose (`NAN_PROVIDER=keyword`) is a choice and is not marked degraded. An empty
`find_related` result, for any of the reasons above, is not proof that nothing related exists.

`.stats()` reports `total_calls`, `degraded_count` and `degradation_rate`, so silence is measurable.

## Runtime telemetry

Telemetry answers, from live use, the three production questions: *does it
work?* (errors, fallbacks), *does it work well?* (empty-rate, score drift),
*at what cost?* (latency). It is **opt-in and off by default**: nothing is
written until you set `telemetryPath` in the settings file (or
`NAN_TELEMETRY_PATH` in the environment). One JSON event per tool call:

```json
{"ts":"2026-11-30T20:24:05Z","tool":"smart_search","query":"engram benchmark",
 "source":"engram_db","n_candidates":12,"n_results":5,"top_score":0.83,
 "tiers":{"strong":2,"weak":3},"provider":"nan","degraded":false,
 "degraded_reason":null,"latency_ms":412.0}
```

Contract: never raises (a telemetry failure can never break retrieval),
self-rotates at 1 MiB so the live log stays bounded, stores the query text
truncated to 200 characters (enough to mine misses, small enough to stay
compact). Both transports — native bridge and MCP server — run through one
shared execution path, so events cannot drift between them.

### Test vs real calls

Every event carries a `test` boolean. The source of truth is the environment
variable `NAN_TELEMETRY_MODE` (read at call time, so it is a per-process
property, not an import-time constant):

- `NAN_TELEMETRY_MODE=test` (case-insensitive) → `"test": true` — harness,
  bench, and manual trial calls.
- unset or any other value → `"test": false` — a real call.

`tools/test_mcp.py` sets `test` mode itself, so runs through the test harness
never pollute the real log. Old events written before this field existed are
treated as real (the change is additive; older readers ignore the field).

Inspect and maintain it with the repo tool. `report` and `queries` describe
**real events only** by default, so the production picture is never diluted
by harness runs:

```bash
python3 tools/telemetry_tool.py report                    # health over real calls (real/test split + per-tool breakdown)
python3 tools/telemetry_tool.py report --include-test     # fold test-tagged calls back in
python3 tools/telemetry_tool.py queries                   # miss mining over real calls, every tool
python3 tools/telemetry_tool.py queries --test            # miss mining over test calls only
python3 tools/telemetry_tool.py paths                     # every telemetry file, with sizes
python3 tools/telemetry_tool.py compact                   # dated compressed archive + truncate + purge
python3 tools/telemetry_tool.py prune --test              # preview: drop the test-tagged events
python3 tools/telemetry_tool.py prune --test --yes        # apply: remove test events from the live log
python3 tools/telemetry_tool.py purge --yes               # remove every telemetry file
```

`report` ends with one line per tool — calls, empty rate, degraded rate and
p95 latency — so a healthy `smart_search` cannot mask a `find_related` that
returns nothing. `queries` lists the groups of **every** tool, not just
`smart_search`: the columns are `tool`, `calls`, `empty`, `degr`, `avg_ms`,
and the group text (the query for `smart_search`, `obs:<id>` for
`find_related`).

`prune` rewrites the live log in place, dropping events matched by any of the
given filters (OR semantics): `--test`, `--query SUBSTR` (case-insensitive
substring on the query), `--obs-id ID`, `--before YYYY-MM-DD` (strictly
before). Without `--yes` it only previews how many events each filter would
drop and the resulting file size, like `purge`. Lines that are not valid
JSON — a truncated tail, garbage — are preserved verbatim and never dropped.
Use it to clear accumulated test calls while keeping the real ones that tell
you whether smart-retrieval works well with Engram.

`compact` archives the live log into `events.compact.<date>.jsonl` (one line
per (tool, query) group with call counts, empty counts, degradation and
latency), truncates the live log, and deletes archives older than
`--keep-days` (default 30). Nothing accumulates: the live log is bounded by
rotation, history is bounded by compaction, `prune` clears selected events
(test calls, one bad day, one query), and `purge --yes` removes every trace
when you want it gone.

### Reviewing it

`telemetry-review` is an agent skill (LLM-first) encoding the
evidence-driven loop: read `report`/`queries`, classify misses (corpus gap vs
candidate generation vs ranking), then accept, maintain, or propose a change
validated against the bench. Ask any session in this repo to "revisar telemetría"
or "telemetry review" to run it. The canonical copy lives in the repository at
`skills/telemetry-review/`; `./install.sh` installs it into the machine-local
`.agents/skills/` (git-ignored agent state, so a worktree never drifts from the
skill the agent actually loads).

## Benchmarks

Measured, not claimed, and every number here links to the record that carries its method, error bars and caveats:
[the benchmark record](docs/benchmark.md). `bench/` is the in-repo lab — 70 Engram-style memories and **75
queries** (25 lexical / 25 paraphrase / 25 conceptual), with every arm ranking **the same candidate pool** from the
same inputs, so the setup cannot decide the outcome. Regenerate everything with one command:

```bash
export NAN_API_KEY="$(security find-generic-password -s NAN_KEY -w)"   # optional
python3 bench/run_benchmark.py        # full run: publishes the evidence below
python3 bench/make_charts.py          # rebuilds the SVGs from bench/results/summary.json
python3 bench/audit_queries.py        # proves paraphrases share no content word
```

**Two embedding endpoints in one run.** Two manual runs diffed by hand cannot promise the same queries, the same
candidate pool or the same reranker, so a second endpoint measures both semantic arms in one session with
mean/p50/p95 latency ([how](bench/README.md#two-embedding-endpoints-in-one-run)):

```bash
export NAN_API_KEY="$(security find-generic-password -s NAN_KEY -w)"   # rerank stays here
python3 bench/run_benchmark.py --embed-base-url-b http://localhost:<port>/v1 --embed-model-b <model>
```

Those flags fall back to the benchmark-only variables in [Settings](#settings). They are read by the benchmark,
never by the provider, and without one declared the run is byte-for-byte the run above.

![Retrieval ablation](bench/results/ablation.svg)

### What each piece is for

No piece here replaces another. Engram is a good first stage, the lexical fallback is instant and never fails, and
embeddings add the meaning that neither has. This table exists to answer one operational question — **which
combination should the agent use for the query in front of it?** — not to crown one.

Same 75 queries, same candidate pool, so the only difference is the route:

| Route | recall@1 | recall@5 | recall@10 | MRR@10 | nDCG@5 | Reach for it when |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| `keyword` — stdlib fallback | 0.420 | 0.560 | 0.620 | 0.575 | 0.530 | latency matters more than recall, or no key is available |
| `engram` — Engram's own FTS5 | 0.433 | 0.587 | 0.640 | 0.603 | 0.555 | you want Engram's ranking untouched |
| `engram+vectors` — Engram recall, embeddings re-rank | 0.453 | 0.607 | 0.653 | 0.626 | 0.578 | a cheap boost without paying for rerank |
| `engram+pipeline` — Engram recall, full pipeline | 0.500 | 0.633 | 0.660 | 0.669 | 0.614 | you must keep Engram as the first stage |
| `semantic` — embeddings rank the whole corpus | 0.660 | 0.840 | 0.920 | 0.852 | 0.798 | recall matters and the corpus fits in memory |

Paired bootstrap of the semantic route against the lexical fallback, 10,000 resamples, 95% CI — every interval
excludes zero, so the gain is not a sampling accident: **recall@1 +0.240 ± 0.097**, recall@5 +0.281 ± 0.107,
nDCG@5 +0.269 ± 0.095.

**The one number that decides the route.** Engram's first stage puts at least one relevant memory in its top 40
for **72%** of queries (recall@40 0.667). Any reranker stacked on top inherits that ceiling — not because it
ranks badly, but because it cannot promote what was never returned. So the practical rule is:

- corpus fits in memory, and recall is the goal → let embeddings rank everything;
- corpus is large, or Engram is the system of record → let Engram recall, and let the pipeline order what it
  returns, knowing 28% of targets are out of reach before ranking starts.

Neither rule is a win for a component. Both routes are shipped, and which one runs is a setting.

### Where it helps, and where it does not

**recall@5 by query class** (the same runs as above):

| Class | keyword | Engram | Engram + pipeline | ours (full corpus) |
| :--- | ---: | ---: | ---: | ---: |
| lexical | 0.980 | 0.980 | 0.980 | **1.000** |
| **paraphrase** | 0.040 | 0.120 | 0.200 | **0.840** |
| conceptual | 0.660 | 0.660 | **0.720** | 0.680 |

Queries that share no content word with their target go from **4% to 84% recall@5**. Lexical is untouched.
Conceptual is a wash, and we say so: across five runs it has landed anywhere from 0.44 to 0.72, so no stable
claim is made in either direction.

### Which fusion, and when

Every strategy is selectable (`--fusion`, or the `fusion` setting) so the choice can be made per deployment
rather than argued:

| Fusion | recall@1 | recall@5 | recall@10 | Shape of the job |
| :--- | ---: | ---: | ---: | :--- |
| weighted (default) | 0.600 | 0.787 | 0.860 | you trust both scores and want the top of the list right |
| rrf (k=60) | 0.473 | 0.647 | **0.887** | you read a wide window and only need the target somewhere near the top |
| gated | 0.460 | 0.607 | 0.707 | kept because it was measured; it did not pay off here |
| keyword only (`--fusion keyword`) | 0.420 | 0.560 | 0.620 | no semantic provider at all |

Rank fusion (`rrf`) is the mainstream default in the literature; here it gives up the headline metrics and
takes recall@10 instead. That is not a verdict against it: it ignores score magnitudes, and at this corpus size the
magnitudes carry signal. On a corpus where the scores are poorly calibrated, the rank-based route is the
sensible one — which is exactly why it stayed in the box.

### Read the numbers with their error bars

One run, a remote reranker: aggregates are stable, per-class numbers are not. The run-to-run range, the latency
tail, the scope, the degenerate union arm, the pooled ground truth and the two retracted numbers are in the record
— [section 8](docs/benchmark.md#8-the-ablation-record-error-bars-cache-and-two-retractions).

## Design

Small composable pieces, each independently testable:

| Piece | File | What it does |
| :--- | :--- | :--- |
| `SmartRetrieval` | `src/smart_retrieval.py` | public API; wires the pieces below |
| `Provider` | `src/providers.py` | `embed()` / `rerank()` / `is_available()` / `name()`; NaN, Keyword, OpenAI |
| `EmbeddingStore` | `src/stores.py` | content-hash vector cache; a warm store never re-embeds |
| `RerankStore` | `src/stores.py` | content-hash score cache; a warm store never re-reranks |
| `Fusion` | `src/fusion.py` | `WeightedFusion` (default), `RRFFusion`, `GatedFusion` |
| Tiering | `src/tiering.py` | `smart`/`soft`/`weak` from the per-query score distribution |
| `MemoryFactors` | `src/memory.py` | optional recency decay and trust weighting |
| `EngramSource` | `src/sources.py` | read-only access to `~/.engram/engram.db` |
| MCP server | `tools/smart_retrieval_mcp.py` | stdio server exposing both tools to Pi / Gentle Shell |

Deliberate non-goals, so the shape stays a library and not a platform: the ones listed in [What it deliberately
does not do](#what-it-deliberately-does-not-do), and no required dependency at any scale — the `openai` SDK is
optional because the fallback is pure standard library.

`SMART_THRESHOLD` / `SOFT_THRESHOLD` still exist as constructor arguments so existing callers keep working, but
they are **deprecated and unused**: a fixed absolute cut is exactly the failure mode the per-query tiering
replaced. Setting them changes nothing.

## Tests

```bash
python -m pytest -q
```

**253 tests.** The suite runs with **no** `NAN_API_KEY` set — the KeywordProvider path is fully covered.

## License

MIT — see [LICENSE](LICENSE).
