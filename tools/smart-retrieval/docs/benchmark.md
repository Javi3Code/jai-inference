# Benchmarking: what a run may do, and what makes it evidence

This page is the policy behind `bench/`. How to run the harness, which arms exist and which knobs
move them lives in [bench/README.md](../bench/README.md); this page is about the two rules that
decide whether the numbers coming out of it may be published.

## 1. A benchmark must not be a denial of service

The harness talks to a remote endpoint that enforces a rate limit **per API key**, and that limit is
shared with everything else the account is doing. A single full run fires several hundred HTTP
requests — a 75-query, four-arm run is roughly 300 remote calls. Repeating whole A/B runs to get a
spread therefore throttled the owner's own work: the endpoint started answering `429 Too Many
Requests`, and the runs kept going, quietly producing degraded rows that look exactly like
measurements.

Two consequences, both acted on:

- **Pacing is on by default.** Remote calls go through a token bucket at a rate deliberately set
  well below the documented cap, because the machine shares the account with a human. The flag, the
  environment variable and the default value are listed in
  [bench/README.md](../bench/README.md#request-budget-the-bench-must-not-throttle-its-own-owner).
  The default was **lowered from 20 rpm to 10** after a real run paced at 20 still collected 23 × 429:
  the rest of the account was spending the same key. The rate is not a guess about the cap, it is a
  consequence of having measured what the account actually had left.
- **Loopback is exempt, by URL host only.** A local endpoint has no shared budget, and pacing it
  would add artificial delay to the latency the harness is measuring. Detection is `localhost`,
  `*.localhost` and loopback addresses — never a product name, never DNS.
- **The plan comes before the spend.** Every run prints a cost estimate before its first call: how
  many embed and rerank requests the selected arms and query count imply, and how long pacing will
  make it. `--dry-run` prints the same plan plus each arm's endpoint host and exits without sending
  anything, which is how someone decides *when* to run. An estimate longer than the budget window
  needs `--allow-long-run`: a run that would take an hour is a decision, not a default.

The rerank half is the driver of that cost: it is still served remotely and it is one call per query,
so the rerank count — not the embeddings count — is what determines whether a repetition fits.

## 2. A throttled run is not a measurement

A `429` does not mean "this query was slow". It means the row was computed while the remote side was
refusing work, so its quality and latency describe the throttle, not the method. The harness
therefore treats a throttle as a **stop**, not a nuisance:

- the first `429` ends the run: every later request is refused before it is built, so a violation is
  counted once instead of being recommitted for the rest of the pass. The run writes scratch
  artifacts plus an `aborted` block (reason, queries completed and attempted), prints an explanation
  and exits with code **3** — never `0`. Counting violations while continuing to violate is exactly
  the behaviour this rule removes;
- each `429` is counted per arm and per capability (`embed` / `rerank`), and the bench does **not**
  retry it — a retry spends more of the budget that is just refused and hides the event;
- continuing is opt-in (`--continue-on-throttle`) for the rare deliberate case. A continued run is
  still not evidence: status `3`, scratch artifacts only, `throttling.continued: true`;
- the count is printed, written into the JSON artifacts under `throttling`, and shown as a
  `429 responses` row in the A/B table, so an unthrottled column of zeros is a statement too;
- the observed cost is written next to it, per arm and per capability, under `requests`, so the next
  run's plan can be checked against what the last one actually spent;
- a throttled run writes `results/scratch.*` and never overwrites the committed `latest.*` or `ab.*`
  evidence;
- `bench/aggregate_runs.py` refuses to fold a throttled run into a distribution. `--force` folds it in
  anyway and the warning stays in the output, so a forced average can never be mistaken for evidence.

## 3. What makes a run publishable

A number reaches a decision only when all of these hold:

1. **The full, unflagged recipe** — every arm, the default rerank depth, one corpus and one query set.
   Subsets, depth experiments and A/B runs write `ab.*` or `scratch.*` and leave the committed
   evidence alone.
2. **No `429` in the run, and exit code `0`.** Check `throttling.total` in the JSON, not the absence of
   visible failures; a run that exits `3` is throttled and never publishable.
3. **Repeated, not repeated until it looks good.** One run is a point estimate; the harness is not
   bit-for-bit reproducible because the ranking depends on a remote rerank call. Three runs become a
   median with a min–max spread, and the spread is reported with the median.
4. **The artifact is committed.** A claim nobody can re-read is a claim nobody can check.

## 4. First measurement (one run)

The first measurement of the embedding-endpoint A/B, recorded here as the sanitised record of the run.
The generated artifacts of that run are local output and are not published: they embed the configured
endpoints, ports and model ids, so they describe a machine rather than a result (see
[bench/.gitignore](../bench/.gitignore)). The arms are named by the role they played, not by what
served them.

| metric | local embeddings | remote embeddings |
| :--- | ---: | ---: |
| recall@1 | 0.640 | 0.613 |
| recall@5 | 0.787 | 0.820 |
| recall@10 | 0.867 | 0.887 |
| mrr@10 | 0.831 | 0.817 |
| ndcg@5 | 0.766 | 0.766 |
| ndcg@10 | 0.798 | 0.792 |
| latency p50 | 468.7 ms | 918.9 ms |
| latency p95 | 4172.9 ms | 11067.2 ms |

**Conditions.** 75 queries over a 70-document corpus, the same candidate pool and the same keyword
scores for both arms, one shared reranker held constant, and **one run**: both arms ran in the same
session, so the only intended difference between the columns is where the vectors came from.

**How to read it.**

- **Quality is a wash.** The arms trade wins: the local arm leads the top of the ranking (recall@1,
  mrr@10, ndcg@10) and the remote arm leads depth (recall@5, recall@10); ndcg@5 is identical. This
  harness has documented run-to-run variance on recall@1 of 0.627–0.653 across identical runs, which
  is wider than the recall@1 difference here, so a top-of-ranking win is **not established**. The
  deeper-recall gap (~0.02–0.03) is larger than that documented range, but it was not re-measured
  across repeats, so it stays an open question rather than a finding.
- **Latency is the unambiguous result.** Roughly half the p50 and a quarter of the p95 for the local
  arm — a gap far wider than any plausible run-to-run noise, and the property an interactive tool
  actually notices.
- **The remote column is "remote under a shared budget".** These same runs were spending the shared
  per-key request budget described in section 1, so contention and pacing sit inside the remote
  arm's latency. The magnitude is a property of that budget, not the endpoint's intrinsic latency,
  and it must be read that way.
- **One run is a point estimate.** The rules in section 3 apply: this is the first measurement, not a
  distribution. A three-run repetition is what would turn any of it into a spread.
- **What it supports.** Serving embeddings locally while the reranker stays remote is the direction
  these numbers favour. It does not move the module's defaults: a local endpoint is a machine's
  configuration, not a library's.

## 5. Second measurement: embedding throughput

A throughput measurement of the local embedding path, taken while establishing whether client-side
batching was worth changing here. It answered the question by removing it — batching is already handled
upstream — so the honest result is "no change warranted", and the numbers that showed it belong in a
record rather than in a note.

**Method.** Repeatable as stated, and no more precise than that: the same fixed set of documents each
time; the same local embedding endpoint; every call issued through the module's own provider rather than
a hand-rolled HTTP client; wall-clock taken around the whole call, not per document; words counted by
splitting the document text on whitespace; all figures rounded. Because each figure is rounded
independently, recomputing a words-per-second quotient from the tables gives small differences — the
quotient is a derived number, not a second observation.

**Steady state**, three shapes of the same endpoint:

| shape | documents | words | wall clock | words/s |
| :--- | ---: | ---: | ---: | ---: |
| many short documents | 38 | 17 509 | 16.3 s | ~1 075 |
| fewer documents | 19 | 7 951 | 7.1 s | ~1 117 |
| one long document | 1 | 1 635 | 1.5 s | ~1 084 |

Throughput is flat across document counts spanning 1 to 38 and document lengths spanning a short entry to
a 1 635-word document, which is what linearity in tokens looks like and is the reason those three shapes
were chosen.

**Grouping**, the same 38 documents and 17 509 words, three request shapes:

| shape | wall clock |
| :--- | ---: |
| one document per request | 19.0 s |
| one batch of all 38 | 17.0 s |
| sorted into batches of 8 | 16.1 s |

The 38-document row of the steady-state table and the single-batch row here are separate runs of the
same document set, which is why their wall clocks differ by under a second rather than agreeing.

**Withdrawn figure.** An earlier experiment over ten documents suggested a 2.25x penalty for not sorting
by length. It is withdrawn, not explained away: server-side caching carried between the two calls meant
the second call was answering from a warm cache, so the comparison measured the cache instead of the
ordering. The contaminated figure stays in this record on purpose — a record that deletes its own failed
measurement invites the next person to re-run it.

**What these numbers support, and nothing more.** On this stack, embedding cost is linear in tokens and
independent of how the inputs are grouped into requests. That is consistent with a serving stack that
already groups a batch by input length and restores caller order, so the padding penalty is already
handled upstream and no client-side batching change is warranted. It is a decision not to change code,
and it carries four limits:

- Each shape ran once. None of the gaps carries a spread, so the 0.9 s between the sorted shape and the
  single batch is not established, and the 2.9 s cost of one document per request is a direction rather
  than a measured penalty.
- The two batched shapes differ in batch size as well as in ordering, so the 0.9 s between them cannot
  be attributed to sorting alone.
- It says nothing about a stack that does **not** sort, where the batching rules are different ones.
- It measures this endpoint on this machine, with the documents this corpus happens to contain.

The external practice behind the mechanism — padding waste, and what a server that does not sort should
budget instead — is recorded in [research-notes.md section
6](research-notes.md#6-a-measured-surprise-batching-padding-and-what-was-already-fixed), which cites these
figures back to this section.

## 6. Third measurement: embedding variants, and what the instruction buys

The paced A/B against the remote reranker — both embedding variants over the same queries, one reranker held
constant — aborted on its first `429` at query 11 of 75, after 21 requests in two minutes and with pacing set
below the documented cap. That is the shared budget of section 1 already spent elsewhere, not a pace too fast
for the endpoint, and the run was **not re-run**: the comparison needed the account idle and did not get it.
The embedder question was answered instead without touching the rerank budget, because it needs no reranker.

**Method.** Pure cosine ranking over the same 75 queries and 70 documents as the ablation, with no reranker, no
fusion, no tiering and no first-stage filter. Each row is one embedding model, either sending the query-side task
instruction on queries only (documents never carry it) or sending the raw query. Held that way, the table
isolates what the embedder contributes and nothing else.

| model | instruction | recall@1 | recall@5 | nDCG@5 |
| --- | --- | ---: | ---: | ---: |
| larger | without | 0.467 | 0.733 | 0.639 |
| larger | with | **0.620** | **0.893** | **0.805** |
| smaller | without | 0.580 | 0.827 | 0.758 |
| smaller | with | 0.593 | 0.847 | 0.782 |

**Throughput, same measurement.** Embedding 20 documents / 8 227 words took 1.4 s with the smaller model and
7.9 s with the larger one: about **5.6x**. Same method as section 5 — the same fixed document set each time,
every call through the module's own provider, wall clock around the whole call, words counted by splitting the
text on whitespace, figures rounded. The larger model's figure agrees with the ~1 075 words per second measured
there, which is the check that it is the same cost curve and not a different method.

**The decision this records.** The shipped configuration enables the query instruction, because it recovers
**0.153 recall@1 for the larger model at no cost** — no extra request, no extra latency, only the text actually
sent changed. And it keeps the larger model, chosen for quality over the smaller one's **5.6x** latency
advantage: with the instruction the larger model leads by +0.027 recall@1, +0.046 recall@5 and +0.023 nDCG@5.
The instruction, not the parameter count, carries most of the gain; size is the smaller and paid-for part of it.
The instruction is carried by local configuration rather than by a module default, so the library stays agnostic
and any instruction-aware embedder is configured the same way.

**Caveats.**

- **Pure cosine, not the pipeline.** No reranker, no fusion, no first-stage filter: this table says what the
  embedder contributes and nothing about the end-to-end ordering.
- **The end-to-end effect is measured separately.** The paced comparison against the remote reranker aborted at
  query 11 of 75 on the first rate-limit response; section 7 re-ran it to completion. No figure in this section
  stands for the full pipeline.
- **One run, no spread.** These are point estimates under the rule in section 3; the margins inside the table are
  what one run showed, and the +0.027-sized gaps are the ones to treat with the most suspicion.
- **A defect, not a model property.** The uninstructed rows are the configuration we had been shipping. The
  recovery came from sending the instruction the embedder documents, on the query side only.

The same numbers head the [repository README](../README.md#at-a-glance), which links back here for the record.

## 7. Fourth measurement: the instruction end to end, and what the reranker absorbs

Section 6 measured the instruction where it is largest, in pure cosine, and left the end-to-end effect
explicitly unmeasured. This closes that gap with the reranker in the loop, and the answer is smaller than
section 6 suggests.

**Method.** The full pipeline over the same 75 queries and 70 documents: keyword first stage, local
embeddings, remote reranker, weighted fusion. One variable held constant across the two runs — the query-side
instruction — with the same embedder, the same reranker and the same corpus on both sides. Both runs
completed 75 of 75 queries. The rerank score cache was shared, keyed on the endpoint, the reranker model,
the raw query and the candidate documents; the instruction is not part of that key, because it changes the
embedding and not the query the reranker reads, so the second run reused the first run's scores.

| metric | without | with | delta |
| --- | ---: | ---: | ---: |
| recall@1 | 0.693 | **0.713** | +0.020 |
| recall@5 | 0.840 | **0.887** | +0.047 |
| recall@10 | 0.920 | **0.960** | +0.040 |
| MRR@10 | 0.884 | **0.913** | +0.029 |
| nDCG@5 | 0.820 | **0.858** | +0.038 |
| nDCG@10 | 0.851 | **0.887** | +0.035 |

By query class, recall@1 and recall@5:

| class | recall@1 | recall@5 |
| --- | --- | --- |
| lexical | 0.980 → 0.980 (±0) | 1.000 → 0.980 (−0.020) |
| paraphrase | 0.700 → **0.780** (+0.080) | 0.840 → **0.960** (+0.120) |
| conceptual | 0.400 → 0.380 (−0.020) | 0.680 → **0.720** (+0.040) |

**What the reranker absorbs.** Section 6 measured +0.153 recall@1 for the instruction in pure cosine. Here
the same instruction is worth **+0.020**. This is not a contradiction and not a loss: the reranker re-reads
the candidates the embedder retrieved and reorders them, so it repairs much of what a better query
representation would have done. The instruction is worth **0.153 where there is no reranker and 0.020 where
there is one**, and the second number is the one that describes a shipped pipeline.

**The honest reading of +0.020.** Section 8 records a run-to-run range of 0.627–0.660 on recall@1 for
identical configurations — a spread of 0.033, wider than this delta. So the headline figure is **not
established** by one run each, and is not claimed as established. What is established is the shape: every
metric moves the same way, and the gain concentrates where section 6 predicted it would — paraphrase, at
+0.080 recall@1 and +0.120 recall@5, the class that depends on wording rather than on lexical overlap.

**Caveats.**

- **One run per arm.** The +0.020 headline sits inside the documented run-to-run noise. The by-class split
  is the more trustworthy part of this table, because it is a larger movement in the same direction.
- **Latency is not comparable.** Both runs crossed rate-limit responses while the shared budget was spent
  elsewhere; the recorded p95 is the throttle, not the model. Section 5 is the throughput record.
- **The reranker is shared and remote.** Its scores are cached by query and candidate set, so the second
  run is cheaper than the first; the cache changes what a run costs, not what it measures.
- **Conceptual queries stay weak.** 0.38 recall@1 with the instruction, 0.40 without. Neither configuration
  solves them, and the instruction is not the lever for that class.

## 8. The ablation record: error bars, cache, and two retractions

The ablation tables themselves stay in the [repository README](../README.md#benchmarks); this section holds the
part of that record a newcomer should not have to hold in their head at once, so the front page can stay
scannable.

- **Run-to-run variance is real.** The ranking depends on a remote reranker, so repeated identical runs of the
  `semantic` arm gave recall@1 of 0.627, 0.640, 0.647, 0.653 and 0.660. The bootstrap interval covers query
  sampling, **not** re-run variance; the published figures are one run, and per-class numbers move more than the
  aggregates.
- **Latency.** p50 ≈ 1.0 s for any semantic arm, p95 up to ~11 s under load (the provider retries 429/5xx rather
  than silently degrading, which is what inflates the tail). Both remote calls are cached by content hash: a warm
  query never re-embeds the corpus, and the same query over the same documents never re-reranks them — the rerank
  cache is keyed on the rerank endpoint, the rerank model, the query text and every document's content, so a hit
  returns the stored scores and changes latency only. The `keyword` and `engram` arms cost under a millisecond.
- **The cache exists because of one measured ask.** Live telemetry on a real corpus had one observation queried
  eight times — the same query text against the same candidate contents, re-reranked every time, while
  `find_related` ran at a median of 7 s and a maximum of 18.9 s in that period. Nothing about those answers could
  change between asks, so the rerank score cache stores the numbers instead of paying a request: same endpoint,
  same model, same query and same document contents is a hit, and a hit changes latency only. The telemetry log
  itself is local and unpublished, so these two figures are a point estimate of the cost the cache removes, not a
  distribution.
- **Scope.** 70 synthetic-but-realistic memories, 75 queries, one machine, one language pair, ground truth
  authored by the same person who wrote the corpus. Treat it as a proof of the mechanism, not a leaderboard.
- **A first-stage filter can only lose at this size.** With 70 memories, "Engram's top-k unioned with our
  full-corpus ranking" is just the full corpus, so the union arm is degenerate and is deliberately absent.
  Filtering would earn its place only when the corpus is much larger than the rerank window; at 70 documents the
  honest configuration is Engram as the store and our vectors ranking all of it.
- **Ground truth is extended, not hidden.** `bench/results/latest.md` lists pooled ids that either arm retrieved
  and nobody judged, so the next round can extend the labels instead of scoring discoveries as misses.
- **Two corrections kept on the record.** An earlier build published RRF at 0.073 and called it catastrophic —
  that number was a bug in our rerank window, not in RRF, and the claim is retracted. The same bug had the keyword
  fallback returning candidates in arrival order instead of ranked; that one cost ~0.4 recall@1. Both now have
  regression tests.

## 9. Reading the result

- Report the spread, not the best run. A difference inside the observed run-to-run range is noise,
  and saying so is part of the result.
- Keep the distinction between what was measured here and what a vendor documents: external practice
  lives in [research-notes.md](research-notes.md) and is labelled as documented, inferred or
  contested; measured numbers live in this page (section 4 for the embedding A/B, section 5 for
  embedding throughput, section 6 for the embedding variants and the instruction, section 7 for the
  instruction end to end, section 8 for the ablation's error bars) and in [bench/results/](../bench/results/) and the [repository
  README](../README.md#benchmarks) for the ablation.
- When a run cannot be made clean (the endpoint is busy, the checkpoint is missing), record the
  obstacle and the affected artifact instead of publishing a point estimate and a caveat in
  different files.
