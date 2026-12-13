# Fusion strategies, measured

Same 75 queries, same 70-observation corpus, same candidate pool for every arm. Only the fusion strategy
changes. Produced by `bench/run_benchmark.py --fusion <variant>`.

| Fusion | recall@1 | recall@5 | recall@10 | MRR@10 | nDCG@5 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| keyword only | 0.420 | 0.560 | 0.620 | 0.575 | 0.530 |
| **weighted (default)** | **0.600** | **0.787** | 0.860 | **0.758** | **0.725** |
| rrf (k=60) | 0.473 | 0.647 | **0.887** | 0.633 | 0.605 |
| gated rrf | 0.460 | 0.607 | 0.707 | 0.578 | 0.578 |

## Which one to use

- **weighted** wins recall@1, recall@5, MRR and nDCG@5: it is the default.
- **rrf** wins recall@10. If your consumer reads a wide window and only cares that the right document is
  somewhere near the top, RRF's rank-only fusion is the better fit and is one flag away.
- **gated** (semantic only when keyword confidence is low) was implemented, measured, and lost on every metric
  here. It stays available so the result is reproducible; it is not the default.

## Correction on the record

An earlier build measured RRF at recall@1 0.073 and this file called it "catastrophic on this corpus". That
number was produced by a rerank-window bug — `rerank_depth` sliced the first N candidates in arrival order
instead of the best N — which pinned most of the corpus at `rerank_score = 0.0`. With the bug fixed, RRF scores
0.473. The earlier claim is retracted: it indicted the method for a defect in our pipeline.

## By query class (weighted vs keyword)

| Class | Arm | recall@1 | recall@5 | MRR@10 | nDCG@5 |
| :--- | :--- | ---: | ---: | ---: | ---: |
| lexical | keyword | 0.980 | 0.980 | 1.000 | 0.985 |
| lexical | weighted | 0.980 | 1.000 | 1.000 | 0.995 |
| paraphrase | keyword | 0.000 | 0.040 | 0.021 | 0.015 |
| paraphrase | weighted | **0.620** | **0.920** | **0.755** | **0.787** |
| conceptual | keyword | 0.280 | 0.660 | 0.703 | 0.590 |
| conceptual | weighted | 0.200 | 0.440 | 0.519 | 0.394 |

No lexical regression; the paraphrase win is the point; the conceptual regression is a real cost, stated rather
than averaged away.
