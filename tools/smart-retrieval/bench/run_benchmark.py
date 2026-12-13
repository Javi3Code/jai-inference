"""Benchmark: does semantic ranking beat keyword ranking on the same candidates?

Experiment design (the whole point):
    Both arms receive the SAME candidate pool (the full corpus) with the SAME
    keyword scores. Only the ranking differs. That isolates ranking quality and
    is the only fair comparison -- giving one arm more candidates, or no
    candidates, would decide the winner by experimental setup instead of by the
    method.

    arm "keyword"  : SmartRetrieval(KeywordProvider())  -> reorders by keyword_score
    arm "semantic" : SmartRetrieval(NaNProvider())      -> reorders by hybrid score
                                                        (0.6*cosine + 0.4*rerank)

    A third arm is deliberately absent: "keyword top-k then semantic rerank of
    those k" collapses to the keyword arm on paraphrase queries, because
    keyword returns nothing to rerank. That collapse is the finding, not an
    oversight.

    A second embeddings endpoint (--embed-base-url-b) adds arm "semantic-b"
    next to "semantic": same queries, same candidate pool, same reranker, only
    the embeddings endpoint differs. That is the local-versus-remote decision
    measured in one run instead of two runs diffed by hand.

Usage:
    python3 bench/run_benchmark.py              # both arms (needs NAN_API_KEY)
    python3 bench/run_benchmark.py --offline    # keyword arm only
    python3 bench/run_benchmark.py --fusion gated  # test gated fusion
    python3 bench/run_benchmark.py --arms engram,keyword  # ablation
    python3 bench/run_benchmark.py --embed-base-url-b http://127.0.0.1:8000/v1 \
        --embed-model-b qwen3-embedding        # A/B of two embedding endpoints
    python3 bench/run_benchmark.py --arms semantic,semantic-b --rerank-depth 10
                                               # measure one rerank-depth change
    python3 bench/run_benchmark.py --rpm 5     # quieter still: slower, but the owner
                                               # keeps their share of the account budget

    Remote calls are paced at 10 requests/minute by default (--rpm or
    NAN_BENCH_RPM); loopback endpoints are never paced. The first 429 ends the
    run: later requests are refused before they are sent, scratch artifacts are
    written with the throttle report, and the exit code is EXIT_THROTTLED (3).
    --continue-on-throttle is the explicit way to keep going, and it still leaves
    the run unpublishable.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import statistics
import sys
import time
import urllib.error
from pathlib import Path
from typing import Any, Dict, List, Optional

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent
RESULTS_DIR = BENCH_DIR / "results"

# The module under test lives flat in src/.
sys.path.insert(0, str(REPO_ROOT / "src"))

from providers import KeywordProvider, NaNProvider
from smart_retrieval import SmartRetrieval
from fusion import RRFFusion, WeightedFusion, KeywordOnlyFusion, GatedFusion
from engram_engine import EngramEngine
from rate_limit import (
    DEFAULT_MAX_RUN_MINUTES,
    DEFAULT_RPM,
    MAX_MINUTES_ENV_VAR,
    RPM_ENV_VAR,
    RequestBudget,
    RequestThrottled,
    endpoint_host,
    is_loopback_endpoint,
    make_bucket,
    resolve_max_minutes,
    resolve_rpm,
)

TOKEN_RE = re.compile(r"[a-z0-9_]+")

# The two arms the A/B compares. Names, never endpoints: which endpoint a run
# used is configuration, and the report reads it back from the provider.
SEMANTIC_ARM = "semantic"
SECOND_EMBED_ARM = "semantic-b"
AB_ARMS = (SEMANTIC_ARM, SECOND_EMBED_ARM)

# The module's documented default. A run at this depth is the published recipe;
# any other depth is an experiment and must not overwrite the committed evidence.
DEFAULT_RERANK_DEPTH = 20

# A run that saw a 429 is not a measurement, whether it stopped at the first one
# or continued under --continue-on-throttle. Its own exit code, so a script can
# tell "throttled" from "failed" from "clean".
EXIT_THROTTLED = 3

# Deliberately small: enough to stop "the/and/de/la" from carrying a match,
# not a tuned IR pipeline. The baseline should be ordinary, not sabotaged or
# secretly strong.
STOPWORDS = frozenset(
    """the a an and or of to in on for with without how what why when
    is are was were be been it its this that these those from by as at
    de la el los las un una unos unas y o que como para con sin por
    en al del se su sus es son fue era""".split()
)


def tokenize(text: str) -> list[str]:
    return [t for t in TOKEN_RE.findall(text.lower()) if t not in STOPWORDS]


def keyword_score(query: str, item: dict) -> float:
    """Plain overlap coefficient over content+title. No external deps, no TF-IDF.

    This is intentionally the same class of scorer the KeywordProvider fallback
    uses, so the baseline is the fallback being shipped -- not a straw man.
    """
    q = set(tokenize(query))
    if not q:
        return 0.0
    d = set(tokenize(f"{item.get('title', '')} {item.get('content', '')}"))
    if not d:
        return 0.0
    return len(q & d) / len(q)


# --- metrics -----------------------------------------------------------------


def recall_at_k(relevant: list[int], retrieved: list[int], k: int) -> float:
    if not relevant:
        return 0.0
    return len(set(relevant) & set(retrieved[:k])) / len(relevant)


def mrr_at_k(relevant: list[int], retrieved: list[int], k: int) -> float:
    for rank, rid in enumerate(retrieved[:k], start=1):
        if rid in relevant:
            return 1.0 / rank
    return 0.0


def ndcg_at_k(relevant: list[int], retrieved: list[int], k: int) -> float:
    """Binary-relevance nDCG."""
    if not relevant:
        return 0.0
    ideal = sum(1.0 / math.log2(i + 1) for i in range(1, min(k, len(relevant)) + 1))
    if ideal == 0.0:
        return 0.0
    dcg = 0.0
    for rank, rid in enumerate(retrieved[:k], start=1):
        if rid in set(relevant):
            dcg += 1.0 / math.log2(rank + 1)
    return dcg / ideal


METRICS = {
    "recall@1": lambda rel, ret: recall_at_k(rel, ret, 1),
    "recall@5": lambda rel, ret: recall_at_k(rel, ret, 5),
    "recall@10": lambda rel, ret: recall_at_k(rel, ret, 10),
    "mrr@10": lambda rel, ret: mrr_at_k(rel, ret, 10),
    "ndcg@5": lambda rel, ret: ndcg_at_k(rel, ret, 5),
    "ndcg@10": lambda rel, ret: ndcg_at_k(rel, ret, 10),
}


# --- bootstrap ---------------------------------------------------------------


def bootstrap_metrics(
    rows: list[dict], 
    arm_names: list[str], 
    metric_names: list[str], 
    class_names: list[str],
    iterations: int = 10000, 
    seed: int = 42
) -> dict:
    """
    Performs paired bootstrap on query indices to compute CIs and paired differences.
    Returns a dict containing means and CIs.
    """
    import random
    random.seed(seed)
    
    # Group rows by arm and query for paired sampling
    query_to_rows = {}
    for r in rows:
        q = r["query"]
        if q not in query_to_rows:
            query_to_rows[q] = {}
        query_to_rows[q][r["arm"]] = r
    
    # We only bootstrap queries that are present in ALL arms
    eligible_queries = [q for q, arm_map in query_to_rows.items() if all(a in arm_map for a in arm_names)]
    n = len(eligible_queries)
    if n == 0:
        return {}

    # Iteration results
    iter_metrics = {a: {m: [] for m in metric_names} for a in arm_names}
    iter_by_class = {a: {c: {m: [] for m in metric_names} for c in class_names} for a in arm_names}
    iter_diffs = {m: [] for m in metric_names}

    for _ in range(iterations):
        # Sample indices with replacement
        sample_indices = [random.randrange(n) for _ in range(n)]
        
        # Results for this iteration
        current_iter_metrics = {a: {m: 0.0 for m in metric_names} for a in arm_names}
        current_iter_by_class = {a: {c: {m: 0.0 for m in metric_names} for c in class_names} for a in arm_names}
        current_iter_counts_by_class = {a: {c: 0 for c in class_names} for a in arm_names}
        current_iter_diffs = {m: 0.0 for m in metric_names}
        
        # Calculate metrics for each arm
        for a in arm_names:
            for idx in sample_indices:
                q = eligible_queries[idx]
                r = query_to_rows[q][a]
                for m in metric_names:
                    current_iter_metrics[a][m] += r[m]
                
                cls = r["class"]
                if cls in class_names:
                    current_iter_counts_by_class[a][cls] += 1
                    for m in metric_names:
                        current_iter_by_class[a][cls][m] += r[m]

        # Average for this iteration
        for a in arm_names:
            for m in metric_names:
                iter_metrics[a][m].append(current_iter_metrics[a][m] / n)
            for cls in class_names:
                count = current_iter_counts_by_class[a][cls]
                for m in metric_names:
                    if count > 0:
                        iter_by_class[a][cls][m].append(current_iter_by_class[a][cls][m] / count)
                    else:
                        iter_by_class[a][cls][m].append(0.0)

        # Calculate paired differences (assuming semantic is second in arm_names)
        # If we have semantic and keyword, arm_names might be ['keyword', 'semantic']
        # We want (semantic - keyword)
        if len(arm_names) >= 2:
            a1, a2 = arm_names[0], arm_names[1]
            for m in metric_names:
                diff = 0.0
                for idx in sample_indices:
                    q = eligible_queries[idx]
                    diff += (query_to_rows[q][a2][m] - query_to_rows[q][a1][m])
                current_iter_diffs[m] = diff / n
                iter_diffs[m].append(current_iter_diffs[m])

    # Aggregate results
    def get_ci(data):
        if not data: return 0.0, 0.0
        data = sorted(data)
        mean = statistics.fmean(data)
        # 95% CI: 2.5th and 97.5th percentiles
        low = data[int(0.025 * len(data))]
        high = data[int(0.975 * len(data))]
        return mean, (high - low) / 2

    final_results = {"bootstrap": {}}
    
    # Main metrics CI
    for a in arm_names:
        final_results["bootstrap"][a] = {}
        for m in metric_names:
            mean, hw = get_ci(iter_metrics[a][m])
            final_results["bootstrap"][a][m] = (mean, hw)
            
    # By class metrics CI
    for a in arm_names:
        final_results["bootstrap"][a]["by_class"] = {}
        for cls in class_names:
            final_results["bootstrap"][a]["by_class"][cls] = {}
            for m in metric_names:
                mean, hw = get_ci(iter_by_class[a][cls][m])
                final_results["bootstrap"][a]["by_class"][cls][m] = (mean, hw)

    # Differences CI
    if len(arm_names) >= 2:
        a1, a2 = arm_names[0], arm_names[1]
        final_results["bootstrap"]["difference"] = {}
        for m in metric_names:
            mean, hw = get_ci(iter_diffs[m])
            final_results["bootstrap"]["difference"][m] = (mean, hw)

    return final_results


# --- runner ------------------------------------------------------------------


def load_jsonl(path: Path) -> list[dict]:
    with path.open(encoding="utf-8") as fh:
        return [json.loads(line) for line in fh if line.strip()]


def build_candidates(corpus: list[dict], query: str) -> list[dict]:
    """Identical candidate pool for every arm."""
    return [
        {
            "id": item["id"],
            "title": item.get("title", ""),
            "content": item.get("content", ""),
            "keyword_score": keyword_score(query, item),
        }
        for item in corpus
    ]


def run_arm(arm: str, retriever, query: str, candidates: list[dict], top_k: int) -> list[int]:
    started = time.perf_counter()
    ranked = retriever.smart_search(query, keyword_results=candidates, top_k=top_k)
    elapsed_ms = (time.perf_counter() - started) * 1000.0
    ids = [r.get("id") for r in ranked if r.get("id") is not None]
    return ids, elapsed_ms


class PacedNaNProvider(NaNProvider):
    """``NaNProvider`` whose remote requests spend from the run's budget.

    Pacing wraps ``_request`` -- the single place this client issues an HTTP
    call -- so the rate holds per request, not per arm or per query, and a
    loopback endpoint is left alone: it has no shared budget, and delaying it
    would distort the very latency the bench measures.

    Retries are disabled deliberately. A 429 retried inside the provider hides
    the throttle from the count this run must report, and spends more of the
    budget the remote just refused. The 429 therefore raises, the arm records an
    error row, and the run reports itself as throttled instead of publishing
    degraded rows as measurements.
    """

    def __init__(self, budget: Optional[RequestBudget] = None, **kwargs: Any):
        super().__init__(**kwargs)
        self.budget = budget if budget is not None else RequestBudget()
        self.max_retries = 0

    def _request(
        self,
        method: str,
        path: str,
        body: Dict[str, Any],
        *,
        base_url: str,
        api_key: Optional[str],
        capability: str,
    ) -> Dict[str, Any]:
        if self.budget.halted:
            # Raised *before* the request is built: a run that was refused once
            # must not keep spending the budget to find out it is still refused.
            raise RequestThrottled(
                f"{capability} request not sent: the remote answered 429 and this run "
                "does not continue past a throttle (--continue-on-throttle overrides)"
            )
        if not api_key:
            # No credential means no request: the provider raises before it builds
            # one, and counting it here would inflate the run's cost with calls it
            # never made.
            return self._send(
                method,
                path,
                body,
                base_url=base_url,
                api_key=api_key,
                capability=capability,
            )
        paced = not is_loopback_endpoint(base_url)
        if paced:
            self.budget.take()
        # Counted whether or not it was paced: a local embedding call is still a
        # request the run made, and the run's cost has to be readable afterwards.
        self.budget.note_request(capability, paced=paced)
        try:
            return self._send(
                method,
                path,
                body,
                base_url=base_url,
                api_key=api_key,
                capability=capability,
            )
        except urllib.error.HTTPError as exc:
            if exc.code == 429:
                self.budget.note_throttle(capability)
            raise

    def _send(
        self,
        method: str,
        path: str,
        body: Dict[str, Any],
        *,
        base_url: str,
        api_key: Optional[str],
        capability: str,
    ) -> Dict[str, Any]:
        """The actual transport call. Tests replace this, never the network."""
        return super()._request(
            method,
            path,
            body,
            base_url=base_url,
            api_key=api_key,
            capability=capability,
        )


def provider_with_embed_endpoint(
    base_url: str,
    model: Optional[str] = None,
    api_key: Optional[str] = None,
    budget: Optional[RequestBudget] = None,
) -> PacedNaNProvider:
    """A provider whose embeddings go to *base_url*, rerank untouched.

    ``NaNProvider`` resolves every capability from the environment in
    ``__init__``, so the A/B endpoint is applied to the instance here instead of
    through a new constructor: the provider stays configuration-driven, the
    bench states the override explicitly, and ``fingerprint()`` follows
    ``embed_base_url``/``embed_model`` on its own. That last part is what keeps
    the two arms' embedding caches apart -- a shared identity would serve one
    endpoint's vectors for the other, which is a wrong answer, not a slow one.
    """
    provider = PacedNaNProvider(budget=budget)
    provider.embed_base_url = base_url.rstrip("/")
    if model:
        provider.embed_model = model
    if api_key:
        provider.embed_api_key = api_key
    return provider


def second_embed_endpoint(args: argparse.Namespace) -> Optional[dict]:
    """The optional second embeddings endpoint for the A/B, or ``None``.

    Flags win over the environment, and the variables mirror the ones the
    provider already resolves (``NAN_EMBED_BASE_URL``/``NAN_EMBED_MODEL``) with
    a ``_B`` suffix marking the second endpoint of one run. The bench reads
    them; the provider never does, so an ordinary run is unaffected.
    """
    base_url = args.embed_base_url_b or os.environ.get("NAN_EMBED_BASE_URL_B")
    model = args.embed_model_b or os.environ.get("NAN_EMBED_MODEL_B")
    api_key = os.environ.get("NAN_EMBED_API_KEY_B")
    if not base_url:
        if model:
            raise SystemExit(
                "error: --embed-model-b needs --embed-base-url-b "
                "(or NAN_EMBED_BASE_URL_B), because a model alone names no endpoint"
            )
        return None
    return {"base_url": base_url, "model": model, "api_key": api_key}


def build_semantic_retriever(
    provider, fusion_name: Optional[str], rerank_depth: int = DEFAULT_RERANK_DEPTH
) -> SmartRetrieval:
    """The semantic arm for *provider*, with the fusion the run asked for.

    One recipe for both embedding endpoints: if the two sides fused
    differently, the A/B would report the fusion as the difference. The rerank
    depth is shared for the same reason -- a depth experiment moves both sides
    together, so the endpoint stays the only difference in the A/B.
    """
    if fusion_name == "keyword":
        return SmartRetrieval(provider=KeywordProvider())
    if fusion_name == "weighted":
        return SmartRetrieval(
            provider=provider, fusion=WeightedFusion(), rerank_depth=rerank_depth
        )
    if fusion_name == "rrf":
        return SmartRetrieval(
            provider=provider, fusion=RRFFusion(), rerank_depth=rerank_depth
        )
    if fusion_name == "gated":
        return SmartRetrieval(
            provider=provider, fusion=GatedFusion(RRFFusion()), rerank_depth=rerank_depth
        )
    return SmartRetrieval(provider=provider, rerank_depth=rerank_depth)


def build_arm_configs(args: argparse.Namespace, engine: EngramEngine):
    """Every arm this run asks for, plus the provider the LEGO arms reuse.

    Kept out of ``main`` so the arm set is inspectable without running 75
    queries: for an A/B, *which* arms exist and what they embed against is the
    whole measurement. Construction stays offline -- ``is_available()`` never
    probes.
    """
    # One bucket for the whole run -- the remote limit belongs to the API key,
    # not to an arm -- and one budget object per arm, so a 429 is attributable
    # to the column that hit it instead of being pooled into an anonymous total.
    rpm = resolve_rpm(args)
    bucket = make_bucket(rpm)
    continue_past_throttle = bool(getattr(args, "continue_on_throttle", False))

    def new_budget() -> RequestBudget:
        return RequestBudget(
            rpm=rpm, bucket=bucket, continue_on_throttle=continue_past_throttle
        )

    def new_provider() -> PacedNaNProvider:
        return PacedNaNProvider(budget=new_budget())

    arm_configs: dict[str, object] = {
        "keyword": {"retriever": SmartRetrieval(provider=KeywordProvider())}
    }
    provider: Optional[NaNProvider] = None

    if args.offline:
        print("offline: keyword arm only (semantic arm needs NAN_API_KEY)")
    elif not os.environ.get("NAN_API_KEY"):
        print("warning: NAN_API_KEY is not set -> semantic arm skipped")
        print('hint: export NAN_API_KEY="$(security find-generic-password -s NAN_KEY -w)"')
    else:
        provider = new_provider()
        if not provider.is_available():
            print("warning: NaN provider reported unavailable -> semantic arm skipped")
        else:
            arm_configs[SEMANTIC_ARM] = {
                "retriever": build_semantic_retriever(
                    provider, args.fusion, args.rerank_depth
                )
            }

    second = second_embed_endpoint(args)
    if second is not None:
        if args.offline:
            print("note: --offline requested -> second embedding endpoint not measured")
        elif args.fusion == "keyword":
            # `--fusion keyword` swaps both providers for the keyword one, so a
            # second arm would be the first arm under another name: two identical
            # columns look like a result and are not one.
            print(
                "note: --fusion keyword leaves nothing to compare -> "
                "second embedding endpoint not measured"
            )
        else:
            provider_b = provider_with_embed_endpoint(**second, budget=new_budget())
            if not provider_b.is_available():
                print(
                    "warning: second embedding endpoint has no credential "
                    "(set NAN_EMBED_API_KEY_B) -> arm 'semantic-b' skipped"
                )
            else:
                retriever_b = build_semantic_retriever(
                    provider_b, args.fusion, args.rerank_depth
                )
                # Two columns over one endpoint would look like a result and be
                # none: say so instead of printing a delta of zero.
                if (
                    provider is not None
                    and provider_b.fingerprint() == provider.fingerprint()
                ):
                    print(
                        "warning: both semantic arms embed with the same endpoint and "
                        "model -> the A/B compares nothing"
                    )
                arm_configs[SECOND_EMBED_ARM] = {"retriever": retriever_b}

    # Add LEGO arms
    if os.environ.get("NAN_API_KEY"):
        # engram
        arm_configs["engram"] = {"retriever": LegoRetriever(engine, mode="engram")}

        # Each LEGO arm gets its own paced provider. Sharing the semantic arm's
        # instance would pool three arms' 429s into one column, and handing it
        # `provider=None` -- which `--offline` used to do -- let SmartRetrieval
        # auto-select an *unpaced* NaNProvider, i.e. the budget was bypassed by
        # the arms that make the most requests.
        arm_configs["engram+vectors"] = {
            "retriever": LegoRetriever(
                engine,
                mode="engram+vectors",
                provider=new_provider(),
                fusion=WeightedFusion(w_keyword=0.0, w_semantic=1.0, w_rerank=0.0),
                rerank_depth=args.rerank_depth,
            )
        }

        # engram+pipeline (full)
        arm_configs["engram+pipeline"] = {
            "retriever": LegoRetriever(
                engine,
                mode="engram+pipeline",
                provider=new_provider(),
                rerank_depth=args.rerank_depth,
            )
        }

    return arm_configs, provider


def select_arms(arm_configs: dict, args: argparse.Namespace) -> dict:
    """Apply ``--arms`` to the configured set, keeping configuration order."""
    if not args.arms:
        return arm_configs
    selected = args.arms.split(",")
    return {a: c for a, c in arm_configs.items() if a in selected}


def embed_endpoint_info(retriever) -> dict:
    """What an arm actually embeds with, read from the provider that ran.

    Not from the flags: a report must describe the run, not the intent, and
    ``fingerprint()`` is the same identity the embedding cache keys on, so two
    columns can be told apart without re-reading the command line.
    """
    provider = getattr(retriever, "provider", None)
    if provider is None:
        return {}
    return {
        "provider": provider.name(),
        "embed_base_url": getattr(provider, "embed_base_url", None),
        "embed_model": getattr(provider, "embed_model", None),
        "cache_identity": provider.fingerprint(),
    }


def retriever_budget(retriever) -> Optional[RequestBudget]:
    """The request budget of the provider behind *retriever*, if it has one."""
    provider = getattr(retriever, "provider", None)
    return getattr(provider, "budget", None)


def throttling_report(arm_configs: dict, rpm: int) -> dict:
    """Per-arm 429 counts, the run total, and the rate the run was paced at.

    Read from the providers that ran, like ``embed_endpoint_info``: a count is a
    property of the arm that hit it, and a report that cannot say *which* column
    was throttled cannot be acted on.
    """
    arms: Dict[str, Dict[str, int]] = {}
    total = 0
    continued = False
    for arm, config in arm_configs.items():
        budget = retriever_budget(config["retriever"])
        if budget is None:
            continue
        arms[arm] = dict(budget.throttles)
        total += budget.total
        continued = continued or budget.continue_on_throttle
    return {"rpm": rpm, "total": total, "continued": continued, "arms": arms}


def run_was_halted(arm_configs: dict) -> bool:
    """Whether any arm must stop sending because the run already saw a 429."""
    for config in arm_configs.values():
        budget = retriever_budget(config["retriever"])
        if budget is not None and budget.halted:
            return True
    return False


def requests_report(arm_configs: dict, rpm: int) -> dict:
    """Requests actually made, per arm and per capability, plus the run totals.

    The reranker is one call per query, so ``rerank_requests`` is the number that
    decides whether a run fits the shared budget; ``paced_requests`` is how many
    of them went to a remote endpoint and therefore spent from it.
    """
    arms: Dict[str, Dict[str, Dict[str, int]]] = {}
    embed = rerank = paced = 0
    for arm, config in arm_configs.items():
        budget = retriever_budget(config["retriever"])
        if budget is None:
            continue
        arms[arm] = {
            "requests": dict(budget.requests),
            "paced_requests": dict(budget.paced_requests),
        }
        embed += budget.requests.get("embed", 0)
        rerank += budget.requests.get("rerank", 0)
        paced += budget.paced_total
    return {
        "rpm": rpm,
        "embed_requests": embed,
        "rerank_requests": rerank,
        "requests": embed + rerank,
        "paced_requests": paced,
        "arms": arms,
    }


def throttle_notice(report: dict) -> str:
    """The printed throttle line, empty when the run was never throttled."""
    block = report.get("throttling") or {}
    total = block.get("total") or 0
    if not total:
        return ""
    parts = []
    for arm, counts in (block.get("arms") or {}).items():
        if counts:
            parts.append(f"{arm} " + ", ".join(f"{cap}={n}" for cap, n in sorted(counts.items())))
    detail = "; ".join(parts) if parts else "per arm"
    return (
        f"throttle: {total} x 429 ({detail}) -- a throttled run is not a measurement; "
        "lower --rpm or wait for the shared budget to clear"
    )


def results_slug_for(report: dict, publish: bool) -> str:
    """Where this run's artifacts go.

    ``latest`` is the published ablation and ``ab`` is the committed A/B evidence,
    so a throttled run may write neither: it goes to the git-ignored ``scratch``
    and keeps its numbers for inspection without publishing a degraded run.
    """
    if (report.get("throttling") or {}).get("total"):
        return "scratch"
    if publish:
        return "latest"
    return "ab" if "ab_comparison" in report else "scratch"


# ``providers.embed`` sends at most 100 texts per HTTP request.
EMBED_CHUNK_SIZE = 100


def estimate_arm_requests(retriever, query_count: int, corpus_size: int) -> Dict[str, int]:
    """The requests this arm implies, before it makes any.

    Read from the retriever's own shape rather than guessed: the keyword arm and
    the ``engram`` arm make none, a semantic arm embeds the whole pool once and
    then one query per call, and the LEGO arms rebuild their pool per query so
    their doc embedding is charged per query too. ``paced_*`` separates what
    spends the shared budget from what does not, because a loopback endpoint is
    fast but still a request.
    """
    provider = getattr(retriever, "provider", None)
    if provider is None or isinstance(provider, KeywordProvider):
        return {"embed": 0, "rerank": 0, "paced_embed": 0, "paced_rerank": 0}
    if isinstance(retriever, LegoRetriever) and getattr(retriever, "mode", "") == "engram":
        return {"embed": 0, "rerank": 0, "paced_embed": 0, "paced_rerank": 0}

    embed_base_url = getattr(provider, "embed_base_url", "") or ""
    rerank_base_url = getattr(provider, "rerank_base_url", "") or ""
    embed_paced = not is_loopback_endpoint(embed_base_url)
    rerank_paced = not is_loopback_endpoint(rerank_base_url)

    if isinstance(retriever, LegoRetriever):
        # The first stage returns up to 100 candidates per query, i.e. one chunk.
        doc_requests = query_count
    else:
        doc_requests = math.ceil(corpus_size / EMBED_CHUNK_SIZE) if corpus_size else 0

    embeds = doc_requests + query_count
    reranks = query_count
    return {
        "embed": embeds,
        "rerank": reranks,
        "paced_embed": embeds if embed_paced else 0,
        "paced_rerank": reranks if rerank_paced else 0,
    }


def estimate_run(arm_configs: dict, query_count: int, corpus_size: int, rpm: int) -> dict:
    """What this run will cost and how long pacing will make it, before it starts."""
    arms = {
        arm: estimate_arm_requests(config["retriever"], query_count, corpus_size)
        for arm, config in arm_configs.items()
    }
    embed_requests = sum(entry["embed"] for entry in arms.values())
    rerank_requests = sum(entry["rerank"] for entry in arms.values())
    paced_requests = sum(
        entry["paced_embed"] + entry["paced_rerank"] for entry in arms.values()
    )
    # Roughly: one paced request per token, at ``rpm`` tokens per minute.
    minutes = paced_requests / rpm if rpm > 0 else 0.0
    return {
        "arms": arms,
        "queries": query_count,
        "corpus_size": corpus_size,
        "embed_requests": embed_requests,
        "rerank_requests": rerank_requests,
        "requests": embed_requests + rerank_requests,
        "paced_requests": paced_requests,
        "rpm": rpm,
        "estimated_minutes": minutes,
    }


def estimate_line(estimate: dict) -> str:
    """The one line printed before the first call."""
    minutes = estimate["estimated_minutes"]
    pacing = f"~{minutes:.1f} min at {estimate['rpm']} rpm" if estimate["rpm"] else "no pacing"
    return (
        f"estimate: {estimate['requests']} requests "
        f"({estimate['embed_requests']} embed + {estimate['rerank_requests']} rerank), "
        f"{estimate['paced_requests']} paced -> {pacing}"
    )


def exceeds_budget_window(estimate: dict, max_minutes: float) -> bool:
    """Whether the plan is longer than the window the human set."""
    return estimate["estimated_minutes"] > max_minutes


def endpoint_label(url: str) -> str:
    """``host:port`` for a dry run: no path, no query, so no credential leaks."""
    from urllib.parse import urlsplit

    parts = urlsplit(url or "")
    host = endpoint_host(url)
    if not host:
        return "(not set)"
    port = parts.port or {"http": 80, "https": 443}.get(parts.scheme, 0)
    label = f"{host}:{port}" if port else host
    return f"{label} (loopback, unpaced)" if is_loopback_endpoint(url) else label


def render_dry_run(arm_configs: dict, estimate: dict, max_minutes: float) -> str:
    """The plan, printed instead of run: what someone uses to decide *when*."""
    out = [
        "dry run: no request will be sent and no artifact will be written",
        f"arms: {', '.join(arm_configs)}",
    ]
    for arm, config in arm_configs.items():
        provider = getattr(config["retriever"], "provider", None)
        counts = estimate["arms"].get(arm, {})
        if provider is None or isinstance(provider, KeywordProvider):
            out.append(f"  {arm:16s} no remote requests")
            continue
        out.append(
            f"  {arm:16s} embed {endpoint_label(getattr(provider, 'embed_base_url', ''))}"
            f" | rerank {endpoint_label(getattr(provider, 'rerank_base_url', ''))}"
            f" | {counts.get('embed', 0)} embed + {counts.get('rerank', 0)} rerank requests"
        )
    out.append(estimate_line(estimate))
    verdict = "EXCEEDS the window: add --allow-long-run to run it anyway" if exceeds_budget_window(
        estimate, max_minutes
    ) else "fits"
    out.append(f"budget window: {max_minutes:g} min -> {verdict}")
    return "\n".join(out)


class LegoRetriever:
    """
    A composite retriever for the LEGO ablation.
    It uses an EngramEngine as the first-stage retriever and can then
    apply our semantic/rerank pipeline on those candidates.
    """
    def __init__(
        self, 
        engine: EngramEngine,
        mode: str,
        provider: Optional[Any] = None,
        fusion: Optional[Any] = None,
        rerank_depth: int = DEFAULT_RERANK_DEPTH,
    ):
        self.engine = engine
        self.mode = mode # "engram", "engram+vectors", "engram+pipeline"
        self.provider = provider
        self.fusion = fusion
        self.smart_retrieval = SmartRetrieval(
            provider=provider, fusion=fusion, rerank_depth=rerank_depth
        )

    def smart_search(self, query: str, keyword_results: Optional[List[Dict[str, Any]]] = None, top_k: Optional[int] = None) -> List[Dict[str, Any]]:
        k = top_k or 10
        
        if self.mode == "engram":
            # Pure Engram: just return the engine results
            return self.engine.search(query, k)

        elif self.mode == "engram+vectors":
            # 1. Get Engram candidates (using a larger window)
            # We use k=100 to ensure we have a decent pool to rank from
            candidates = self.engine.search(query, k=100)
            # 2. Re-rank them with our semantic/cosine pipeline
            # We use a specific fusion that is just cosine
            return self.smart_retrieval.smart_search(query, keyword_results=candidates, top_k=k)

        elif self.mode == "engram+pipeline":
            # 1. Get Engram candidates
            candidates = self.engine.search(query, k=100)
            # 2. Use the full SmartRetrieval pipeline
            return self.smart_retrieval.smart_search(query, keyword_results=candidates, top_k=k)

        return []


def get_pooling_report(rows: list[dict]) -> list[dict]:
    """
    Identifies IDs retrieved by any arm that were not in the ground truth.
    """
    query_to_relevant = {}
    query_to_retrieved_all = {}
    
    for r in rows:
        q = r["query"]
        if q not in query_to_relevant:
            # An arm that failed has no ranking: it contributes its ground truth
            # but no retrieved ids, instead of crashing the report (a 429 row has
            # neither key set by the error path).
            query_to_relevant[q] = set(r.get("relevant") or [])
            query_to_retrieved_all[q] = set()
        query_to_retrieved_all[q].update(r.get("retrieved") or [])
        
    pooling_report = []
    total_unjudged_count = 0
    for q, relevant in query_to_relevant.items():
        retrieved = query_to_retrieved_all.get(q, set())
        # IDs in retrieved but not in relevant
        unjudged = retrieved - relevant
        if unjudged:
            count = len(unjudged)
            total_unjudged_count += count
            pooling_report.append({
                "query": q,
                "unjudged_ids": list(unjudged),
                "count": count
            })
    return pooling_report, total_unjudged_count


def per_query_records(rows: list[dict]) -> list[dict]:
    """One compact record per (arm, query): the ranking, not the documents.

    Enough to recompute recall@k -- or any rank-based metric -- for every k up to
    the run's ``top_k`` without spending the budget again, and enough to pair two
    arms query by query (which queries improved, which regressed). Document
    contents are deliberately absent: ``corpus.jsonl`` holds them and the ids are
    the join key. A row whose arm raised keeps its record, with ``relevant`` and an
    empty ``retrieved``: a failed query is a result, not a gap.
    """
    return [
        {
            "arm": row["arm"],
            "query": row["query"],
            "class": row.get("class"),
            "relevant": row.get("relevant"),
            "retrieved": list(row.get("retrieved") or []),
            "latency_ms": row.get("latency_ms"),
            "error": row.get("error"),
        }
        for row in rows
    ]


def summarize(rows: list[dict], arm_names: list[str], metric_names: list[str], class_names: list[str], engram_ceiling: float = None) -> dict:
    out: dict = {"arms": {}}
    
    # We must calculate everything including bootstrap
    # First, extract arm-specific rows
    arm_rows_map: dict[str, list[dict]] = {a: [r for r in rows if r["arm"] == a and r.get("error") is None] for a in arm_names}
    
    for arm in arm_names:
        arm_rows = arm_rows_map[arm]
        if not arm_rows:
            out["arms"][arm] = {"status": "no_data"}
            continue
            
        out["arms"][arm] = {"queries": len(arm_rows)}
        
        # Standard metrics
        for m in metric_names:
            out["arms"][arm][m] = statistics.fmean(r[m] for r in arm_rows)
            
        # Latency
        lat = sorted(r["latency_ms"] for r in arm_rows)
        out["arms"][arm]["p50_latency_ms"] = lat[len(lat) // 2]
        out["arms"][arm]["p95_latency_ms"] = lat[int(len(lat) * 0.95)]
        
        # By class
        out["arms"][arm]["by_class"] = {}
        for cls in class_names:
            cls_rows = [r for r in arm_rows if r["class"] == cls]
            if not cls_rows:
                continue
            out["arms"][arm]["by_class"][cls] = {
                m: statistics.fmean(r[m] for r in cls_rows) for m in metric_names
            }
            # Latency per class
            cls_lat = sorted(r["latency_ms"] for r in cls_rows)
            out["arms"][arm]["by_class"][cls]["p50_latency_ms"] = cls_lat[len(cls_lat) // 2]
            out["arms"][arm]["by_class"][cls]["p95_latency_ms"] = cls_lat[int(len(cls_lat) * 0.95)]

    # Bootstrap
    if len(arm_names) > 0:
        # We only bootstrap if we have enough data
        # (simplified: if arms have rows)
        boot = bootstrap_metrics(rows, arm_names, metric_names, class_names)
        if boot:
            out["bootstrap"] = boot

    # Errors
    out["errors"] = [r for r in rows if r.get("error")]
    
    # Pooling
    pool_data, total_unjudged = get_pooling_report(rows)
    out["pooling_report"] = pool_data
    out["total_unjudged_count"] = total_unjudged

    if engram_ceiling is not None:
        out["engram_first_stage_reachability@40"] = engram_ceiling

    # The full report carries every ranking this run produced. Aggregates cannot
    # be un-aggregated, so a paired comparison between two arms -- which queries
    # improved, which regressed -- needs the records themselves, and it has to be
    # possible after the run, never only during it. ``summary.json`` drops this
    # section on purpose: it stays small enough to commit.
    out["per_query"] = per_query_records(rows)

    return out


def summarize_ab(report: dict, rows: list[dict], arm_names: list[str], metric_names: list[str]) -> dict:
    """Quality and latency side by side for the two embedding endpoints.

    Quality and the p50/p95 percentiles are read from ``summarize()``'s own
    aggregates, so the comparison cannot drift from the standard table and there
    is no second metric implementation to keep in step. Only the mean latency is
    added: the standard table carries p50/p95, and a cost comparison wants the
    mean of the same per-query measurements.
    """
    out: dict = {"arms": {}}
    for arm in arm_names:
        block = (report.get("arms") or {}).get(arm) or {}
        arm_rows = [r for r in rows if r["arm"] == arm and r.get("error") is None]
        if block.get("status") == "no_data" or not arm_rows:
            out["arms"][arm] = {"status": "no_data"}
            continue
        entry: dict = {"queries": block.get("queries", len(arm_rows))}
        for m in metric_names:
            if m in block:
                entry[m] = block[m]
        entry["latency_mean_ms"] = statistics.fmean(r["latency_ms"] for r in arm_rows)
        entry["latency_p50_ms"] = block["p50_latency_ms"]
        entry["latency_p95_ms"] = block["p95_latency_ms"]
        out["arms"][arm] = entry
    return out


def attach_ab_comparison(
    report: dict, rows: list[dict], arm_configs: dict, metric_names: list[str]
) -> bool:
    """Add the two-endpoint section, only when both arms actually ran.

    Returns whether it was added. An A/B whose second arm was filtered out by
    ``--arms``, skipped for want of a credential, or lost to ``--offline`` must
    not print an empty comparison that reads like a measurement.
    """
    ab_arms = [a for a in AB_ARMS if a in (report.get("arms") or {}) and a in arm_configs]
    if len(ab_arms) != 2:
        return False
    report["ab_comparison"] = summarize_ab(report, rows, ab_arms, metric_names)
    for arm in ab_arms:
        retriever = arm_configs[arm]["retriever"]
        report["ab_comparison"]["arms"][arm].update(embed_endpoint_info(retriever))
        # The A/B table is the artifact a decision cites, so a throttled column
        # has to be visible in it and not only in the run-level summary -- and so
        # does what each column cost, per capability.
        budget = retriever_budget(retriever)
        report["ab_comparison"]["arms"][arm]["throttled"] = budget.total if budget else 0
        report["ab_comparison"]["arms"][arm]["requests"] = (
            dict(budget.requests) if budget else {}
        )
    return True


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--corpus", default=str(BENCH_DIR / "corpus.jsonl"))
    parser.add_argument("--queries", default=str(BENCH_DIR / "queries.jsonl"))
    parser.add_argument("--top-k", type=int, default=10)
    parser.add_argument("--offline", action="store_true", help="keyword arm only")
    parser.add_argument("--fusion", choices=["keyword", "weighted", "rrf", "gated"], help="fusion strategy")
    parser.add_argument("--arms", help="comma-separated list of arms to run")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print the plan (arms, endpoint hosts, request estimate) and exit "
        "without sending a single request or writing an artifact",
    )
    # A run must not flood the shared endpoint. The default is well below the
    # documented cap because the machine shares the account with a human.
    parser.add_argument(
        "--rpm",
        type=int,
        default=None,
        metavar="N",
        help="remote HTTP requests per minute, paced with a token bucket "
        f"(default: ${RPM_ENV_VAR} or {DEFAULT_RPM}); loopback endpoints are never "
        "paced; 0 disables pacing explicitly",
    )
    parser.add_argument(
        "--max-minutes",
        type=float,
        default=None,
        metavar="M",
        help="budget window: an estimate longer than this needs --allow-long-run "
        f"(default: ${MAX_MINUTES_ENV_VAR} or {DEFAULT_MAX_RUN_MINUTES:g})",
    )
    parser.add_argument(
        "--allow-long-run",
        action="store_true",
        help="start even when the estimate exceeds --max-minutes",
    )
    parser.add_argument(
        "--continue-on-throttle",
        action="store_true",
        help="keep going after a 429 instead of aborting; the run is still recorded "
        "as not-a-measurement (scratch artifacts, refused by the aggregate)",
    )
    # One knob per run: a before/after of the rerank window is two invocations
    # with different values, never two edits to the module.
    parser.add_argument(
        "--rerank-depth",
        type=int,
        default=DEFAULT_RERANK_DEPTH,
        metavar="N",
        help=f"how many candidates the reranker sees per query "
        f"(default: {DEFAULT_RERANK_DEPTH}); any other value is an experiment and "
        "does not overwrite the committed ablation",
    )
    # Second embeddings endpoint for the A/B. The variables mirror the provider's
    # own vocabulary with a `_B` suffix; only the bench reads them.
    parser.add_argument(
        "--embed-base-url-b",
        metavar="URL",
        help="embeddings endpoint for the second semantic arm "
        "(default: $NAN_EMBED_BASE_URL_B; without it no second arm is run)",
    )
    parser.add_argument(
        "--embed-model-b",
        metavar="MODEL",
        help="embeddings model for the second semantic arm (default: $NAN_EMBED_MODEL_B)",
    )
    return parser


def is_publishing_run(args: argparse.Namespace, all_arms) -> bool:
    """Whether this run may overwrite the committed ablation evidence.

    Publishing needs the full, unflagged recipe: not ``--offline``, no ``--arms``
    subset, no second embedding endpoint, and the default rerank depth. A depth
    experiment is a measurement of a change under consideration, and letting it
    replace ``latest.*`` would publish an experiment as the baseline.
    """
    if args.offline or args.arms:
        return False
    if SECOND_EMBED_ARM in all_arms:
        return False
    return args.rerank_depth == DEFAULT_RERANK_DEPTH


def main() -> int:
    parser = build_parser()
    args = parser.parse_args()

    try:
        from providers import KeywordProvider, NaNProvider
        from smart_retrieval import SmartRetrieval
    except ImportError as exc:  # pragma: no cover - env guard
        print(f"error: cannot import the module under test from {REPO_ROOT/'src'}: {exc}")
        print("hint: pip install -e .   (or run from the repository root)")
        return 2

    corpus = load_jsonl(Path(args.corpus))
    queries = load_jsonl(Path(args.queries))
    
    class_names = ("lexical", "paraphrase", "conceptual")
    metric_names = list(METRICS.keys())

    # Initialize Engram Engine (a dry run plans the run, so it needs no engine)
    engine = None if args.dry_run else EngramEngine(Path(args.corpus))

    # Determine arms (and the provider the LEGO arms reuse)
    rpm = resolve_rpm(args)
    max_minutes = resolve_max_minutes(args)
    arm_configs, _ = build_arm_configs(args, engine)

    # Publishing rule: only a run that covers every configured arm may overwrite
    # the committed evidence. Running `--offline`, a subset, or an A/B of two
    # embedding endpoints is a convenience command, and it used to silently
    # clobber the published ablation with a keyword-only result; those now write
    # to a scratch filename instead.
    all_arms = set(arm_configs)
    arm_configs = select_arms(arm_configs, args)
    # `--offline` reduces the configured arms to one, so "covers every configured
    # arm" is not enough: publishing requires the full, unflagged run. An A/B
    # run adds an arm, which is an experiment, not the published ablation.
    ab_run = SECOND_EMBED_ARM in all_arms
    publish = is_publishing_run(args, all_arms)

    # The plan comes before the spend: what this run will cost, and how long
    # pacing will make it. A dry run stops right here, having sent nothing.
    estimate = estimate_run(arm_configs, len(queries), len(corpus), rpm)
    if args.dry_run:
        print(render_dry_run(arm_configs, estimate, max_minutes))
        return 0

    print(f"corpus={len(corpus)} queries={len(queries)} arms={list(arm_configs.keys())} top_k={args.top_k} fusion={args.fusion} rerank_depth={args.rerank_depth} rpm={rpm}")
    print(estimate_line(estimate))
    if exceeds_budget_window(estimate, max_minutes):
        if not args.allow_long_run:
            print(
                f"error: the estimate ({estimate['estimated_minutes']:.1f} min) exceeds the "
                f"{max_minutes:g} min budget window; drop arms, raise --max-minutes, "
                "raise --rpm (faster but more of the shared budget), or pass "
                "--allow-long-run to start anyway"
            )
            return 2
        print(
            f"note: --allow-long-run given for an estimated "
            f"{estimate['estimated_minutes']:.1f} min run"
        )

    rows: list[dict] = []
    aborted_at: Optional[int] = None
    for index, q in enumerate(queries):
        candidates = build_candidates(corpus, q["query"])
        for arm_name, config in arm_configs.items():
            retriever = config["retriever"]
            try:
                ids, latency = run_arm(arm_name, retriever, q["query"], candidates, args.top_k)
            except Exception as exc:  # an arm failing is reported, never hidden
                rows.append(
                    {
                        "arm": arm_name,
                        "query": q["query"],
                        "class": q["class"],
                        # The ground truth is known whether or not the arm answered,
                        # so the failed row still joins to its targets in per_query.
                        "relevant": q["relevant_ids"],
                        "error": f"{type(exc).__name__}: {exc}",
                    }
                )
                print(f"  ! {arm_name}: {type(exc).__name__}: {exc}")
            else:
                row = {
                    "arm": arm_name,
                    "query": q["query"],
                    "class": q["class"],
                    "relevant": q["relevant_ids"],
                    "retrieved": ids,
                    "latency_ms": latency,
                    "error": None,
                }
                for name, fn in METRICS.items():
                    # (relevant, retrieved) -- order matters; swapped args silently
                    # divide by the corpus size instead of the target count.
                    row[name] = fn(q["relevant_ids"], ids)
                rows.append(row)

            # The first 429 ends the run. Counting a violation while continuing to
            # violate is not respect for a shared budget: no further request is
            # issued (the provider refuses to build one) and no further query is
            # attempted.
            if run_was_halted(arm_configs):
                aborted_at = index
                break
        if aborted_at is not None:
            break

    aborted = (
        None
        if aborted_at is None
        else {
            "reason": "throttled",
            "queries_completed": aborted_at,
            "queries_attempted": aborted_at + 1,
            "queries_total": len(queries),
        }
    )

    # Calculate Engram Stage Ceiling (recall@40)
    # Two different things, kept apart on purpose:
    #   reachability@40 - share of queries with AT LEAST ONE target in Engram's top 40.
    #                     This is the true ceiling for a recall@1 claim: if no target is
    #                     reachable, no reranker can put one first.
    #   recall@40       - mean share of targets covered in that window. Strictly lower
    #                     than reachability whenever a query has several targets.
    # Calling one number "the ceiling" hid the distinction, so both are reported.
    engram_ceiling_hits = 0
    engram_recall_sum = 0.0
    for q in queries:
        engram_results = engine.search(q["query"], k=40)
        engram_ids = [r["id"] for r in engram_results]
        relevant = set(q["relevant_ids"])
        if relevant & set(engram_ids):
            engram_ceiling_hits += 1
        if relevant:
            engram_recall_sum += len(relevant & set(engram_ids)) / len(relevant)
    engram_ceiling = engram_ceiling_hits / len(queries)
    report_extra = {"engram_first_stage_recall@40": engram_recall_sum / len(queries)}

    report = summarize(rows, list(arm_configs.keys()), metric_names, class_names, engram_ceiling)
    report.update(report_extra)
    # Side-by-side view of the two embedding endpoints, only when both arms ran.
    attach_ab_comparison(report, rows, arm_configs, metric_names)
    # The request budget is part of the measurement, so it is recorded even when
    # it fired nothing: a run whose pacing is not in the artifact cannot be
    # audited later.
    report["throttling"] = throttling_report(arm_configs, rpm)
    # Cost actually spent, next to the plan above, so a run that cost more than
    # estimated is visible instead of inferred.
    report["requests"] = requests_report(arm_configs, rpm)
    report["estimate"] = estimate
    if aborted is not None:
        report["aborted"] = aborted
    observed = report["requests"]
    print(
        f"requests: {observed['requests']} ({observed['embed_requests']} embed + "
        f"{observed['rerank_requests']} rerank), {observed['paced_requests']} paced"
    )
    notice = throttle_notice(report)
    if notice:
        print(notice)
    if aborted is not None:
        print(
            f"abort: the remote answered 429 during query {aborted['queries_attempted']} "
            f"of {aborted['queries_total']} ({aborted['queries_completed']} completed). "
            "No further request was sent. A throttled run is not a measurement, so only "
            "scratch artifacts were written: lower --rpm (or wait for the shared budget "
            "to clear) and re-run; --continue-on-throttle keeps going anyway."
        )
    # A throttled run is not a measurement, so it may not overwrite the published
    # ablation or the committed A/B evidence; results_slug_for() decides that here
    # and nowhere else.
    results_slug = results_slug_for(report, publish)
    report["metadata"] = {
        "corpus_size": len(corpus),
        "query_count": len(queries),
        "top_k": args.top_k,
        "offline": args.offline,
        "fusion": args.fusion,
        "rerank_depth": args.rerank_depth,
        "rpm": rpm,
        "max_minutes": max_minutes,
        "classes": {
            cls: sum(1 for q in queries if q["class"] == cls)
            for cls in class_names
        },
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "command": " ".join([Path(sys.argv[0]).name, *sys.argv[1:]]),
    }

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    # Two artifacts on purpose:
    #   latest.json  - full report, including every per-query record (``per_query``:
    #                  one entry per arm and query, with the ground truth, the
    #                  retrieved ranking and any error). Regenerable and large, so it
    #                  stays out of git (see .gitignore).
    #   summary.json - aggregates, bootstrap intervals, ablation ceiling and metadata.
    #                  Small enough to commit, and enough to re-derive every number
    #                  the README publishes without trusting the author.
    (RESULTS_DIR / f"{results_slug}.json").write_text(
        json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8"
    )
    # pooling_report's per-query id lists are the single biggest section; the count
    # is the part worth committing, the listing stays in the full report.
    summary = {k: v for k, v in report.items() if k not in ("per_query", "pooling_report")}
    (RESULTS_DIR / (
        "summary.json" if results_slug == "latest" else f"{results_slug}-summary.json"
    )).write_text(
        json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8"
    )
    (RESULTS_DIR / f"{results_slug}.md").write_text(render_markdown(report), encoding="utf-8")
    print(f"\nwrote {RESULTS_DIR}/{results_slug}.md and {results_slug}.json")
    if results_slug != "latest":
        if notice:
            print(
                "note: throttled run -> wrote scratch.*; every committed artifact "
                "(latest.*, ab.*) was left untouched"
            )
        elif "ab_comparison" in report:
            print("note: A/B run -> committed evidence in latest.*/summary.json was left untouched")
        else:
            print("note: subset run -> committed evidence in latest.*/summary.json was left untouched")
    print(render_markdown(report))
    # Throttled, forced or aborted, the run is not a measurement: its exit code
    # must not read as success either.
    return EXIT_THROTTLED if report["throttling"]["total"] else 0


def render_ab_comparison(ab: dict) -> list[str]:
    """The two embedding endpoints side by side, quality and latency.

    Rows are the harness's own metrics (``METRICS``), read from the per-arm
    aggregates ``summarize()`` already produced. The endpoint rows are what make
    the two columns attributable: a run whose endpoints are not printed is a run
    nobody can audit later.
    """
    arms = ab["arms"]
    names = list(arms)
    out = ["## Embedding endpoint A/B", ""]
    out.append(
        "Same queries, same candidate pool, same reranker, same session; only the embeddings "
        "endpoint differs. Quality and percentiles are the ones computed above — this table "
        "adds the mean latency, not a second measurement."
    )
    out.append("")
    out.append("| | " + " | ".join(f"`{n}`" for n in names) + " |")
    out.append("| :--- | " + " | ".join("---:" for _ in names) + " |")

    identity_rows = (
        ("embed endpoint", "embed_base_url"),
        ("embed model", "embed_model"),
        ("cache identity", "cache_identity"),
    )
    for label, key in identity_rows:
        cells = [str(arms[n].get(key) if arms[n].get(key) is not None else "n/a") for n in names]
        out.append(f"| {label} | " + " | ".join(cells) + " |")
    out.append("| queries | " + " | ".join(str(arms[n].get("queries", 0)) for n in names) + " |")

    for name in METRICS:
        if not any(name in arms[n] for n in names):
            continue
        cells = [f"{arms[n][name]:.3f}" if name in arms[n] else "n/a" for n in names]
        out.append(f"| {name} | " + " | ".join(cells) + " |")

    latency_rows = (
        ("latency mean", "latency_mean_ms"),
        ("latency p50", "latency_p50_ms"),
        ("latency p95", "latency_p95_ms"),
    )
    for label, key in latency_rows:
        cells = [f"{arms[n][key]:.1f} ms" if key in arms[n] else "n/a" for n in names]
        out.append(f"| {label} | " + " | ".join(cells) + " |")
    # What each column cost, per capability. The reranker is one call per query,
    # so its column is the one that decides whether a repeat run fits the budget.
    for label, capability in (("embed requests", "embed"), ("rerank requests", "rerank")):
        cells = [str(arms[n].get("requests", {}).get(capability, 0)) for n in names]
        out.append(f"| {label} | " + " | ".join(cells) + " |")
    # Always printed, including the zeros: a column that stayed at 0 429s is a
    # statement about the run, not an empty cell.
    out.append(
        "| 429 responses | "
        + " | ".join(str(arms[n].get("throttled", 0)) for n in names)
        + " |"
    )
    out.append("")
    return out


def render_markdown(report: dict) -> str:
    meta = report["metadata"]
    out = ["# Benchmark results", ""]
    out.append(
        f"Corpus **{meta['corpus_size']}** observations · queries **{meta['query_count']}** "
        f"(lexical {meta['classes']['lexical']} / paraphrase {meta['classes']['paraphrase']} / "
        f"conceptual {meta['classes']['conceptual']}) · top_k **{meta['top_k']}**"
    )
    if meta.get("fusion"):
        out.append(f"Fusion strategy: **{meta['fusion']}**")
    out.append(
        f"Rerank depth: **{meta.get('rerank_depth', DEFAULT_RERANK_DEPTH)}** "
        "(candidates sent to the reranker per query)"
    )
    if report.get("requests"):
        cost = report["requests"]
        planned = (report.get("estimate") or {}).get("requests")
        out.append(
            f"Request cost: **{cost['requests']}** ({cost['embed_requests']} embed + "
            f"{cost['rerank_requests']} rerank), {cost['paced_requests']} paced at "
            f"{cost['rpm']} rpm" + (f"; the plan estimated {planned}" if planned else "")
        )
    out.append("")
    out.append("Both arms rank the **same candidate pool** with the same keyword scores; only the ranking differs.")
    out.append("")

    # A/B of two embeddings endpoints, present only when both arms ran.
    if report.get("ab_comparison"):
        out.extend(render_ab_comparison(report["ab_comparison"]))

    # A throttled run is not a measurement; say so in the artifact, not only on
    # the terminal of whoever happened to be watching.
    if (report.get("throttling") or {}).get("total"):
        out.append("## Throttling")
        out.append("")
        out.append(throttle_notice(report))
        out.append("")
        for arm, counts in sorted((report["throttling"].get("arms") or {}).items()):
            if counts:
                detail = ", ".join(f"{cap}={n}" for cap, n in sorted(counts.items()))
                out.append(f"- `{arm}`: {detail} (429)")
        out.append("")

    # Engram Stage Ceiling
    if "engram_first_stage_reachability@40" in report:
        out.append(
            "**Engram first stage:** reachability@40 "
            f"{report['engram_first_stage_reachability@40']:.3f} "
            "(share of queries with at least one target in its top 40) · "
            f"recall@40 {report.get('engram_first_stage_recall@40', 0.0):.3f} "
            "(mean share of targets covered). A reranker cannot beat reachability."
        )
        out.append("")

    arms = report["arms"]
    arm_names = list(arms.keys())
    
    # Main Metrics Table
    out.append("## Summary Metrics")
    out.append("")
    out.append("| Metric | " + " | ".join(arm_names) + " |")
    out.append("| :--- | " + " | ".join("---:" for _ in arm_names) + " |")
    
    # Metrics to show in table: recall@1,5,10, mrr@10, ndcg@5,10, p50/p95
    display_metrics = ["recall@1", "recall@5", "recall@10", "mrr@10", "ndcg@5", "ndcg@10"]
    for m in display_metrics:
        cells = []
        for a in arm_names:
            if m in arms[a]:
                # Check for bootstrap CI
                if "bootstrap" in report and a in report["bootstrap"]:
                    val, hw = report["bootstrap"][a].get(m, (0.0, 0.0))
                    cells.append(f"{val:.3f} ± {hw:.3f}")
                else:
                    cells.append(f"{arms[a][m]:.3f}")
            else:
                cells.append("n/a")
        out.append(f"| {m} | " + " | ".join(cells) + " |")

    # Latency
    lat_cells = []
    for a in arm_names:
        if "p50_latency_ms" in arms[a]:
            lat_cells.append(f"{arms[a]['p50_latency_ms']:.1f} ms / {arms[a]['p95_latency_ms']:.1f} ms")
        else:
            lat_cells.append("n/a")
    out.append(f"| p50/p95 latency | " + " | ".join(lat_cells) + " |")
    out.append("")

    # Difference Table
    if "bootstrap" in report and "difference" in report["bootstrap"]:
        out.append("## Paired Difference (Semantic - Keyword)")
        out.append("")
        out.append("| Metric | Difference ± Half-Width | Sig? |")
        out.append("| :--- | ---: | :---: |")
        for m in display_metrics:
            if m in report["bootstrap"]["difference"]:
                diff, hw = report["bootstrap"]["difference"][m]
                sig = "✅" if hw < abs(diff) else "❌"
                # Wait, if hw < abs(diff), then the CI [diff-hw, diff+hw] does not contain 0.
                # So it is significant.
                # Actually, if diff is 0.1 and hw is 0.05, then [0.05, 0.15], no zero.
                # If diff is 0.1 and hw is 0.15, then [-0.05, 0.25], contains zero.
                # So sig is diff > hw or diff < -hw.
                # But the condition is: "If a CI straddles zero, say so in the output — do not hide it."
                # "straddles zero" means CI includes zero.
                # If diff=0.1 and hw=0.15, CI is [-0.05, 0.25]. This straddles zero.
                # So sig should be: if abs(diff) > hw then "Yes" else "No (straddles zero)"
                sig = "Yes" if abs(diff) > hw else "No (straddles zero)"
                out.append(f"| {m} | {diff:+.3f} ± {hw:.3f} | {sig} |")
            else:
                out.append(f"| {m} | n/a | n/a |")
        out.append("")

    # By Class Table
    out.append("## By Query Class")
    out.append("")
    out.append("| Class | Arm | recall@1 | recall@5 | mrr@10 | ndcg@5 |")
    out.append("| :--- | :--- | ---: | ---: | ---: | ---: |")
    for cls in ("lexical", "paraphrase", "conceptual"):
        for a in arm_names:
            block = arms[a].get("by_class", {}).get(cls)
            if not block:
                continue
            
            cells = []
            for m in ["recall@1", "recall@5", "mrr@10", "ndcg@5"]:
                if m in block:
                    # Check for bootstrap CI
                    if "bootstrap" in report and a in report["bootstrap"]:
                        val, hw = report["bootstrap"][a]["by_class"][cls].get(m, (0.0, 0.0))
                        cells.append(f"{val:.3f} ± {hw:.3f}")
                    else:
                        cells.append(f"{block[m]:.3f}")
                else:
                    cells.append("n/a")
            out.append(f"| {cls} | {a} | " + " | ".join(cells) + " |")
    out.append("")

    # Pooling Report
    if report.get("pooling_report"):
        out.append("## Pooling Report")
        out.append("")
        out.append("The following IDs were retrieved by at least one arm but were not in the ground truth for their query:")
        out.append("")
        out.append(f"**Total unjudged IDs: {report.get('total_unjudged_count', 0)}**")
        out.append("")
        out.append("| Query | Unjudged IDs |")
        out.append("| :--- | :--- |")
        for item in report["pooling_report"]:
            out.append(f"| {item['query']} | {', '.join(map(str, item['unjudged_ids']))} |")
        out.append("")

    if report.get("errors"):
        out.append("## Errors")
        out.append("")
        for err in report["errors"][:10]:
            out.append(f"- `{err['arm']}` · {err['class']} · {err['error']}")
        out.append("")

    out.append(f"_{meta['generated_at']} · `{meta['command']}`_")
    out.append("")
    return "\n".join(out)


if __name__ == "__main__":
    raise SystemExit(main())
