# Benchmark Results

This directory contains the benchmarking suite for the `smart-retrieval` module and the LEGO composition.

## Arms

- `keyword`: Pure keyword search using `SmartRetrieval` with `KeywordProvider`. This is the fallback behavior.
- `semantic`: The current default semantic arm using `SmartRetrieval` with `NaNProvider` and `WeightedFusion`.
- `semantic-b`: The same arm against a second embeddings endpoint. Present only when one is declared (see
  [Two embedding endpoints in one run](#two-embedding-endpoints-in-one-run)).
- `engram`: A replica of Engram's first-stage retrieval using SQLite FTS5 (trigram).
- `engram+vectors`: The LEGO composition where Engram (first stage) provides candidates, which are then re-ranked using cosine similarity (semantic only).
- `engram+pipeline`: The full LEGO composition where Engram (first stage) provides candidates, which are then processed by the full `SmartRetrieval` pipeline (semantic + rerank + fusion).

## Ablation Study & Acceptance Rule

The ablation measures whether the LEGO composition actually pays off. It is allowed to say no: an arm
that loses is published with its reason, never tuned until it wins.

**Acceptance Rule:**
`engram+pipeline` must beat BOTH `engram` and `keyword` overall, must not regress the lexical class, and should beat `ours` (the `semantic` arm) — or we must explain why it cannot.

### Key Finding: The Engram Stage Ceiling
The LEGO composition inherits the recall limitations of the first-stage retriever. If the Engram FTS5 `MATCH` does not return a relevant document in its initial candidate set, the subsequent semantic and reranking layers cannot recover it. This "ceiling" is reported as `recall@40` of the Engram stage.

## Usage

Run the benchmark:
```bash
python3 bench/run_benchmark.py
```

Run specific arms:
```bash
python3 bench/run_benchmark.py --arms engram,engram+vectors,engram+pipeline,semantic,keyword
```

See what a run will cost before it costs anything:
```bash
python3 bench/run_benchmark.py --dry-run
```

Run offline (keyword only):
```bash
python3 bench/run_benchmark.py --offline
```

## Request budget: the bench must not throttle its own owner

A full run fires several hundred HTTP calls at one shared endpoint. The remote side enforces a
rate limit per API key that is **shared with everything else the account is doing** and answers
`429 Too Many Requests` when it is exceeded. So repeated A/B runs used to throttle the owner's own
work, and the runs kept going, producing degraded rows that look like measurements.

The bench therefore paces remote calls with a token bucket, on by default:

| Knob | Value | Meaning |
| :--- | :--- | :--- |
| `--rpm` | flag | remote HTTP requests per minute |
| `NAN_BENCH_RPM` | environment | same, when the flag is absent; the flag wins |
| — | **10** | the default, used when neither is given |
| `--max-minutes` | flag | budget window for the run's expected duration |
| `NAN_BENCH_MAX_MINUTES` | environment | same, when the flag is absent; the flag wins |
| — | **45** | the default window |
| `--allow-long-run` | flag | required to start when the estimate exceeds the window |
| `--dry-run` | flag | print the plan and exit without sending anything |
| `--continue-on-throttle` | flag | keep going after a `429` instead of aborting (the run stays non-evidence) |

The documented cap is 60 requests/minute. The default is **10** — a sixth of it — because this
machine shares the account with a human: a run that takes the whole budget is a benchmark that stops
the owner from working.

**Why 10 and not 20.** The default **was lowered from 20 after a real run throttled at 20 rpm**: a
601-request plan, paced at 20, still collected `23 x 429` across three arms, because the rest of the
account was using the same key at the time. A rate that only looks safe is what produced that
incident, so the run now takes the slow lane and leaves ~50 requests/minute to the human. The cost is
wall clock: a 75-query, four-arm run (~300 remote calls) takes ~30 minutes at 10 rpm instead of ~15.

`--rpm 0` disables pacing and is the only explicit way to do it; an empty or mistyped variable never
silently turns the budget off.

**Loopback endpoints are never paced.** Detection is by URL host only — `localhost`, `*.localhost`
and any loopback address (`127.0.0.0/8`, `::1`) — never by a product name and never by DNS. A local
server has no shared budget, and delaying it would distort the latency this harness measures. That is
what keeps the local-embeddings arm honest while its rerank calls are still paced.

**The first `429` ends the run.** A budget that counts violations while continuing to commit them is
not respect for a shared budget, so the default is to stop:

1. the request that was refused is counted per arm and per capability (`embed` / `rerank`);
2. every later request raises `RequestThrottled` **before it is built**, so nothing more is sent;
3. the run writes `results/scratch.*` — including the throttle report and `aborted` (reason,
   `queries_completed`, `queries_attempted`, `queries_total`) — prints a short explanation, and exits
   with its own code **3**, never `0`.

The bench also does not retry a `429`: the retry spends more of the budget the remote just refused and
it hides the throttle from the count. The count is surfaced in three places:

- the printed summary, as a `throttle: 1 x 429 (semantic rerank=1)` line;
- the JSON artifacts, under `throttling` (`rpm`, `total`, `continued` and the per-arm counts);
- the A/B table, as a `429 responses` row, always printed so a column of zeros is a statement too.

Continuing past a throttle is opt-in with `--continue-on-throttle`, for the rare case someone
knowingly wants the rest of the pass. Even then the run is not a measurement: it writes
`results/scratch.*` only, marks `throttling.continued: true`, and still exits **3**.

A throttled run never overwrites the committed `latest.*` or `ab.*` evidence, and
`bench/aggregate_runs.py` refuses to fold one into a distribution because its rows are degraded, not
measured: `--force` folds it in anyway and the warning stays in the output.

### Know the cost before it is spent

Rerank stays remote, and the reranker is **one call per query**, so the rerank count is the number
that decides whether a run fits the shared budget. The bench measures its own cost from its arms — no
hand arithmetic:

- every run prints one estimate line at start-up, before the first call:
  `estimate: 376 requests (226 embed + 150 rerank), 376 paced -> ~37.6 min at 10 rpm`;
- the artifacts carry the observed cost per arm and per capability, in the JSON (`requests.arms`) and
  as `embed requests` / `rerank requests` rows in the embedding-endpoint A/B table;
- the `.md` report states the observed cost next to the plan.

The per-arm counts are an upper bound: a semantic arm embeds the whole pool once plus one query per
call, while the LEGO arms rebuild their candidate pool per query, so their doc embedding is charged
per query. A cache hit makes the observed count lower than the plan, never higher.

**Plan before spending:**

```bash
python3 bench/run_benchmark.py --dry-run
```

`--dry-run` prints the resolved arms, each arm's endpoint **host only** (never a path, never a
credential), the per-arm request counts, the estimate and the budget window, then exits `0` having
sent no request and written no artifact. That is what someone uses to decide *when* to run.

If the estimate exceeds the window (`--max-minutes` / `NAN_BENCH_MAX_MINUTES`, default **45**), the
run refuses to start and asks for `--allow-long-run`. Nothing is spent before that decision. At the
default 10 rpm the arithmetic is: a two-arm A/B `semantic,semantic-b` (~226 paced calls) fits
(~23 min), while the full six-arm ablation (~601 paced calls) estimates ~60 minutes and therefore
states its intent with `--allow-long-run` — which is what a one-hour run should require.

The policy — why a benchmark must not be a denial of service, and what makes a run publishable — is
written up in [docs/benchmark.md](../docs/benchmark.md).

## Two embedding endpoints in one run

A local-versus-remote embeddings decision needs both arms over the **same queries, the same candidate
pool and the same session**; two separate runs diffed by hand cannot guarantee any of that. Declare a
second endpoint and the run builds `semantic-b` next to `semantic`:

```bash
export NAN_API_KEY="$(security find-generic-password -s NAN_KEY -w)"   # the reranker stays here
python3 bench/run_benchmark.py \
    --embed-base-url-b http://127.0.0.1:8000/v1 \
    --embed-model-b qwen3-embedding
```

Both arms embed against their own endpoint and **share the rerank endpoint**, so the embeddings are the
only variable. The flags fall back to the environment, which reuses the provider's own vocabulary with a
`_B` suffix:

| Flag | Variable | Meaning |
| :--- | :--- | :--- |
| `--embed-base-url-b` | `NAN_EMBED_BASE_URL_B` | second embeddings endpoint. Without it (flag or variable) no second arm is run and the benchmark behaves exactly as before |
| `--embed-model-b` | `NAN_EMBED_MODEL_B` | embeddings model for that endpoint |
| — | `NAN_EMBED_API_KEY_B` | credential for that endpoint; falls back to the embed key the first arm already resolved |

These variables are read by the benchmark only. The provider resolves `NAN_EMBED_BASE_URL` /
`NAN_EMBED_MODEL` and never looks at the `_B` ones, so an ordinary run is untouched.

The run gains an **Embedding endpoint A/B** table: the same quality metrics as the summary table, plus
mean/p50/p95 latency per arm and each arm's endpoint, model and cache identity. Rows are the harness's
own metric functions and the percentiles come from the same per-query records — the table adds the mean
latency, not a second measurement. The A/B run writes `results/ab.md`, `results/ab-summary.json` and
`results/ab.json`, and leaves the committed `latest.*` evidence alone.

The embedding cache keys on the endpoint that produces the vectors, so one arm can never answer with the
other's embeddings. `--fusion keyword` replaces both providers with the keyword one, leaving nothing to
compare, and the run says so rather than printing an empty table.

## Per-query records: the data a paired test needs

The **full** report — `results/latest.json`, and the `ab.json` / `scratch.json` variants — carries a
`per_query` section: one record per (arm, query), in the order the run produced them.

```json
{
  "arm": "semantic",
  "query": "How to configure the NAN_API_KEY?",
  "class": "lexical",
  "relevant": [12, 34],
  "retrieved": [12, 7, 34, 90],
  "latency_ms": 4021.7,
  "error": null
}
```

`retrieved` is the ranking itself, in rank order, truncated at the run's `top_k`; `relevant` is that
query's ground truth. Together they are enough to recompute `recall@k`, `mrr@k` or `ndcg@k` for every
`k` up to `top_k`, and to compare two arms query by query — which queries improved, which regressed —
**after** the run, without spending the budget a second time. Aggregates cannot be un-aggregated, which
is why the records exist. Document contents are deliberately not repeated: `corpus.jsonl` holds them and
the ids are the join key, so the section stays small.

An arm that raised keeps its record, with `error` set and `retrieved` empty: a failed query is a result,
and silently dropping it would leave a clean-looking run that never happened. Those records are the ones
the arm aggregates already exclude.

`summary.json` contains no `per_query` and no `pooling_report` (`per_query` and `pooling_report` are
filtered out before it is written), so the committable artifact stays small and a clean run's
`summary.json` is byte for byte what it was before this section existed. The section is data only: the
harness reports rankings, it does not run the paired test.

## Structure

- `run_benchmark.py`: The main benchmark runner.
- `engram_engine.py`: A standalone SQLite FTS5 replica of Engram's engine.
- `corpus.jsonl`: The benchmark corpus.
- `queries.jsonl`: The benchmark queries with ground truth.
- `results/`: Directory containing the latest benchmark reports in JSON and Markdown.
  An A/B run writes `ab.md`, `ab-summary.json` and the git-ignored `ab.json` instead of overwriting them.
  The full `*.json` reports carry the per-query records; `*-summary.json` never do.
