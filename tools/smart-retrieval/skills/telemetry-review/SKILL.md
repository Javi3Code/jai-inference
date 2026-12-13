---
name: telemetry-review
description: "Trigger: revisar telemetría, telemetry review, how is smart retrieval doing, minar misses, retrieval health, aceptar resultados, proponer mejoras retrieval. Evidence-driven review loop over smart-retrieval runtime telemetry: read metrics, mine failed queries, then accept, maintain, or propose a measured improvement."
license: Apache-2.0
metadata:
  author: javi3code
  version: "1.0"
---

## Activation Contract

Use when asked to review, assess, or improve smart-retrieval's live behavior from telemetry, or to decide whether current results are acceptable. Not for the benchmark lab (`bench/`) alone, and not for code changes without telemetry or bench evidence.

## Hard Rules

- Run `python3 tools/telemetry_tool.py …` from the repo root; treat its output as the only admissible health evidence.
- Telemetry and `~/.engram/engram.db` are read-only during review. Never tune until it wins: a proposal that loses is reported as lost.
- Never claim "works well" without numbers from `report` and `queries`.
- Proposals wait for explicit user approval before implementation.
- After any accepted improvement, `compact` the log and record the verdict in memory (`smart-retrieval/runtime-telemetry` topic).

## Decision Gates

| Evidence | Verdict |
| --- | --- |
| `total_calls < 50` or `days < 3` | **insufficient** — keep collecting, no verdict |
| empty-rate > 20% | **improve** — mine misses via `queries --sort empty` |
| degraded-rate > 5% | **improve** — investigate provider path (timeout, 429, key) |
| p95 latency > 5000 ms | **improve** — rerank depth / cache candidates |
| empty ≤ 20%, degraded ≤ 5%, p95 ≤ 5000 ms | **accept** — compact and report |
| Log > 5 MB (`paths`) | **maintain** — run `compact` first |

## Execution Steps

1. `python3 tools/telemetry_tool.py report` then `paths`; run `compact` if oversized.
2. Apply the Decision Gates; on **improve**, run `queries --sort empty --top 20`.
3. Classify each miss: corpus gap (nothing relevant stored), candidate generation (EngramSource missed it), or ranking (found but below top-k). Follow `references/miss-classification.md`.
4. For ranking or candidate misses, draft a concrete fix and validate with `python3 bench/run_benchmark.py` before/after; compare against the acceptance rule in `bench/README.md`.
5. For corpus gaps, propose targeted `mem_save`/memory hygiene instead of code change.
6. Present verdict + numbers + proposal; wait for approval if changes are proposed.

## Output Contract

Return: verdict (accept | improve | maintain | insufficient), the `report` numbers behind it, top miss queries with classification, any proposed change with bench evidence, and whether the log was compacted.

## References

- `references/miss-classification.md` — how to classify a failed query and choose the fix.
- `bench/README.md` — acceptance rule and ablation arms.
- `README.md` § Runtime telemetry — event schema and tool commands.
