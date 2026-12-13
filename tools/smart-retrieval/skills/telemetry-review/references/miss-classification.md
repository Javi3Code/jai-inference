# Miss classification guide

A "miss" is a logged `smart_search` call with `n_results: 0` (or consistently
low `top_score` on queries the user clearly expected to hit). Classify before
proposing anything: the fix differs per class, and the wrong class produces
tuning that cannot help.

## Class A — corpus gap

Nothing in `~/.engram/engram.db` is semantically relevant to the query.

**How to check**: run the query (or its key terms) through `mem_search` with
`match_mode: "any"`, and read the top raw hits. If nothing relevant exists in
the store, retrieval is not the problem.

**Fix direction**: memory hygiene — save the missing knowledge with a
deliberate `topic_key`, or improve capture prompts. Do NOT touch retrieval
code: recall cannot exceed what was stored (the bench's "Engram stage ceiling"
lesson generalizes: no reranker recovers what the first stage never saw).

## Class B — candidate generation miss

Relevant observations exist, but `n_candidates` for the event is 0 or tiny:
the candidate source (currently `EngramSource.candidates`, OR-joined LIKE
terms) did not surface them.

**How to check**: the event shows `source` and `n_candidates`. If relevant
rows exist (Class A check passed) but `n_candidates` was 0, generation failed.

**Fix direction**: broaden term handling (synonyms, stemming, FTS5 trigram
like Engram's own engine), or raise the candidate `top_k`. Validate with
`bench/run_benchmark.py --arms engram,engram+pipeline` before/after.

## Class C — ranking miss

Candidates included the relevant document (`n_candidates > 0`) but it ranked
below top-k, or the event shows `top_score` far below the tier the user
expected.

**How to check**: rerun the same query with the same candidates and read the
per-result `keyword_score` / `semantic_score` / `rerank_score` / `tier`.

**Fix direction**: fusion weights, `rerankDepth`, or the rerank head selection.
Any change here MUST go through the bench ablation (`bench/README.md`
acceptance rule) — score fusion regressions are silent and only measurable
against ground truth.

## Non-goals

- Do not delete or rewrite stored memories to make a miss disappear.
- Do not tune thresholds on a single query; classify first, batch same-class
  misses, then propose one fix per class.
- Do not propose changes from the live log alone when `bench/` can measure the
  same decision against ground truth.
