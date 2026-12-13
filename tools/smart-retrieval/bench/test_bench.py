import contextlib
import io
import json
import math
import os
import statistics
import sys
import tempfile
from pathlib import Path

# Add current directory to sys.path to allow importing from bench.run_benchmark
sys.path.append('bench')
try:
    from run_benchmark import recall_at_k, mrr_at_k, ndcg_at_k
except ImportError as e:
    print(f"Import error: {e}")
    sys.exit(1)


# Every endpoint knob the providers or the bench read. A leftover variable from
# the caller's shell would silently decide which arms a test builds.
_ENDPOINT_ENV_VARS = (
    "NAN_API_KEY",
    "NAN_BASE_URL",
    "NAN_TIMEOUT",
    "NAN_MAX_RETRIES",
    "NAN_MAX_RETRY_WAIT",
    "NAN_EMBED_BASE_URL",
    "NAN_EMBED_API_KEY",
    "NAN_EMBED_MODEL",
    "NAN_RERANK_BASE_URL",
    "NAN_RERANK_API_KEY",
    "NAN_RERANK_MODEL",
    "NAN_EMBED_BASE_URL_B",
    "NAN_EMBED_API_KEY_B",
    "NAN_EMBED_MODEL_B",
    "NAN_BENCH_RPM",
    "NAN_BENCH_MAX_MINUTES",
)


@contextlib.contextmanager
def scoped_env(**values):
    """A clean endpoint environment for one test, restored on the way out."""
    saved = dict(os.environ)
    try:
        for name in _ENDPOINT_ENV_VARS:
            os.environ.pop(name, None)
        for name, value in values.items():
            if value is not None:
                os.environ[name] = value
        yield
    finally:
        os.environ.clear()
        os.environ.update(saved)


def _engine():
    """The real corpus, because the arm set depends on it being loadable."""
    from engram_engine import EngramEngine
    from run_benchmark import BENCH_DIR

    return EngramEngine(BENCH_DIR / "corpus.jsonl")


def _offline(provider, marker):
    """A provider with its two network calls replaced by markers.

    The cache-identity test measures vector identity, so the transport is
    irrelevant and must never reach a live endpoint.
    """
    provider.embed = lambda texts: [[float(marker), 0.0] for _ in texts]
    provider.rerank = lambda query, docs: []
    return provider

def test_metrics():
    # Test Data
    rel = [1, 3, 5]
    ret_perfect = [1, 3, 5, 2, 4]
    ret_reversed = [4, 2, 5, 3, 1]
    ret_empty = []
    ret_partial = [1, 2, 4]
    
    print("Running metric tests...")

    # --- Recall@K ---
    print("Testing recall_at_k...")
    assert recall_at_k(rel, ret_perfect, 3) == 1.0
    assert recall_at_k(rel, ret_perfect, 5) == 1.0
    assert recall_at_k(rel, ret_partial, 3) == 1/3
    assert recall_at_k(rel, ret_partial, 5) == 1/3
    assert recall_at_k(rel, ret_empty, 5) == 0.0
    assert recall_at_k(rel, [10, 11, 12], 3) == 0.0
    print("  [PASS] recall_at_k")

    # --- MRR@K ---
    print("Testing mrr_at_k...")
    assert mrr_at_k(rel, ret_perfect, 5) == 1.0
    assert mrr_at_k(rel, [2, 1, 4], 3) == 0.5
    assert mrr_at_k(rel, [2, 4, 3], 3) == 1/3
    assert mrr_at_k(rel, [10, 11, 12], 3) == 0.0
    assert mrr_at_k(rel, [2, 4, 1], 2) == 0.0
    print("  [PASS] mrr_at_k")

    # --- nDCG@K ---
    print("Testing ndcg_at_k...")
    # Perfect
    res = ndcg_at_k(rel, ret_perfect, 3)
    print(f"nDCG Perfect: {res}")
    assert math.isclose(res, 1.0)
    
    # Partial
    res = ndcg_at_k(rel, ret_partial, 3)
    print(f"nDCG Partial: {res}")
    expected = 1.0 / (1.0/math.log2(2) + 1.0/math.log2(3) + 1.0/math.log2(4))
    assert math.isclose(res, expected)
    
    # Reversed
    res = ndcg_at_k(rel, ret_reversed, 5)
    print(f"nDCG Reversed: {res}")
    # hits at i=2, 3, 4 -> log2(4), log2(5), log2(6)
    expected = (1.0/math.log2(4) + 1.0/math.log2(5) + 1.0/math.log2(6)) / (1.0/math.log2(2) + 1.0/math.log2(3) + 1.0/math.log2(4))
    print(f"nDCG Expected Reversed: {expected}")
    assert math.isclose(res, expected)
    
    # Empty
    assert ndcg_at_k(rel, ret_empty, 5) == 0.0
    
    # Single relevant item
    rel_single = [1]
    res = ndcg_at_k(rel_single, [1, 2, 3], 3)
    print(f"nDCG Single Perfect: {res}")
    assert math.isclose(res, 1.0)
    res = ndcg_at_k(rel_single, [2, 1, 3], 3)
    print(f"nDCG Single Non-Perfect: {res}")
    assert math.isclose(res, 1.0 / math.log2(3))
    print("  [PASS] ndcg_at_k")

    print("All metric tests passed!")

def test_wiring():
    """Verifies the expected call order (relevant, retrieved)."""
    print("Testing wiring (call order)...")
    rel = [1, 2, 3]
    ret = [4, 5, 1]
    
    # The call in run_benchmark is fn(relevant_ids, retrieved_ids)
    # If the order is correct:
    mrr_correct = mrr_at_k(rel, ret, 10) # 1/3
    # If swapped:
    mrr_swapped = mrr_at_k(ret, rel, 10) # 1/1 = 1.0
    
    assert math.isclose(mrr_correct, 1/3)
    assert not math.isclose(mrr_swapped, 1/3)
    print("  [PASS] wiring (call order)")



def test_engram_engine_scores_are_positive_and_normalised():
    """Engram's bm25 is negative-is-better; the replica must flip and normalise it.

    Regression guard for a real bug: emitting SQLite's raw bm25 made the fusion
    treat Engram's BEST hit as its worst (0.2 * -11.09 dominated every other
    term), which silently inverted every Engram arm in the ablation.
    """
    import json
    import tempfile
    from pathlib import Path
    from engram_engine import EngramEngine

    corpus = [
        {"id": 1, "title": "Git worktree management", "content": "git worktree manages branches without switching context"},
        {"id": 2, "title": "Carbonara recipe", "content": "guanciale and pecorino, never cream"},
        {"id": 3, "title": "Engram memory store", "content": "observations indexed for retrieval"},
    ]
    tmp = Path(tempfile.mkdtemp()) / "corpus.jsonl"
    tmp.write_text("\n".join(json.dumps(c) for c in corpus), encoding="utf-8")

    engine = EngramEngine(tmp)
    results = engine.search("git worktree", k=3)

    assert results, "expected at least one hit"
    scores = [r["keyword_score"] for r in results]
    assert all(s >= 0 for s in scores), f"scores must be positive, got {scores}"
    assert max(scores) == 1.0, f"best hit must normalise to 1.0, got {max(scores)}"
    assert results[0]["id"] == 1, "best hit must rank first, not last"
    assert scores == sorted(scores, reverse=True), "results must be ordered high-to-low"
    assert all("bm25_raw" in r for r in results), "raw bm25 should stay available for debugging"


def test_second_embed_endpoint_flag_reaches_the_arm():
    """--embed-base-url-b must build a second semantic arm on that endpoint."""
    from run_benchmark import build_arm_configs, build_parser

    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        args = build_parser().parse_args(
            [
                "--embed-base-url-b",
                "http://127.0.0.1:9999/v1",
                "--embed-model-b",
                "model-b",
            ]
        )
        arms, provider_a = build_arm_configs(args, _engine())

    assert list(arms) == [
        "keyword",
        "semantic",
        "semantic-b",
        "engram",
        "engram+vectors",
        "engram+pipeline",
    ], f"unexpected arm set: {list(arms)}"

    arm_a = arms["semantic"]["retriever"]
    arm_b = arms["semantic-b"]["retriever"]
    assert arm_b.provider.embed_base_url == "http://127.0.0.1:9999/v1"
    assert arm_b.provider.embed_model == "model-b"
    # Only embeddings move: the rerank half stays where the environment put it,
    # otherwise the A/B would measure two changes at once.
    assert arm_b.provider.rerank_base_url == provider_a.rerank_base_url
    assert arm_b.provider.rerank_model == provider_a.rerank_model
    # Same ranking recipe on both sides, so the endpoint is the only difference.
    assert type(arm_b.fusion) is type(arm_a.fusion)
    print("  [PASS] second embed endpoint reaches the arm")


def test_second_embed_endpoint_falls_back_to_the_environment():
    """Flags first, then the NAN_EMBED_*_B variables; nothing declared, no arm."""
    from run_benchmark import build_parser, second_embed_endpoint

    with scoped_env(
        NAN_EMBED_BASE_URL_B="http://127.0.0.1:9998/v1",
        NAN_EMBED_MODEL_B="env-model",
    ):
        spec = second_embed_endpoint(build_parser().parse_args([]))
    assert spec == {
        "base_url": "http://127.0.0.1:9998/v1",
        "model": "env-model",
        "api_key": None,
    }, f"environment fallback lost: {spec}"

    with scoped_env(
        NAN_EMBED_BASE_URL_B="http://127.0.0.1:9998/v1",
        NAN_EMBED_MODEL_B="env-model",
        NAN_EMBED_API_KEY_B="local-key",
    ):
        spec = second_embed_endpoint(
            build_parser().parse_args(
                [
                    "--embed-base-url-b",
                    "http://127.0.0.1:9997/v1",
                    "--embed-model-b",
                    "flag-model",
                ]
            )
        )
    assert spec == {
        "base_url": "http://127.0.0.1:9997/v1",
        "model": "flag-model",
        "api_key": "local-key",
    }, f"flags must win over the environment: {spec}"

    # Nothing declared anywhere -> the run is the run we had before.
    with scoped_env(NAN_API_KEY="sk-test", NAN_EMBED_API_KEY_B="local-key"):
        assert second_embed_endpoint(build_parser().parse_args([])) is None
    print("  [PASS] second embed endpoint environment fallback")


def test_second_embed_model_without_base_url_is_refused():
    """A model alone names no endpoint, so the run must stop instead of guessing."""
    from run_benchmark import build_parser, second_embed_endpoint

    with scoped_env():
        try:
            second_embed_endpoint(build_parser().parse_args(["--embed-model-b", "model-b"]))
        except SystemExit as exc:
            assert "embed-base-url-b" in str(exc), f"unhelpful message: {exc}"
        else:
            raise AssertionError("a model without an endpoint must not be accepted")
    print("  [PASS] second embed model without endpoint is refused")


def test_keyword_fusion_leaves_nothing_to_compare():
    """--fusion keyword makes both providers the keyword one, so no second arm."""
    from run_benchmark import build_arm_configs, build_parser

    with scoped_env(NAN_API_KEY="sk-test"):
        args = build_parser().parse_args(
            ["--fusion", "keyword", "--embed-base-url-b", "http://127.0.0.1:9999/v1"]
        )
        arms, _ = build_arm_configs(args, _engine())

    assert "semantic" in arms
    assert "semantic-b" not in arms, (
        "two identical keyword columns must not be published as an A/B"
    )
    print("  [PASS] keyword fusion leaves nothing to compare")


def test_two_embed_endpoints_do_not_share_cached_vectors():
    """Two endpoints, two vector spaces: one cache must not answer for the other."""
    from providers import NaNProvider
    from run_benchmark import provider_with_embed_endpoint
    from stores import EmbeddingStore

    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        provider_a = _offline(NaNProvider(), marker=1.0)
        provider_b = _offline(
            provider_with_embed_endpoint("http://127.0.0.1:9999/v1", "model-b"), marker=2.0
        )

    assert provider_a.fingerprint() != provider_b.fingerprint(), (
        "the two arms must not share a vector-space identity: "
        f"{provider_a.fingerprint()} vs {provider_b.fingerprint()}"
    )

    # One store, the way a shared cache file would be shared in a real run.
    text = "same text, two embedding endpoints"
    store = EmbeddingStore()
    vec_a = store.vectors(provider_a, [text])
    vec_b = store.vectors(provider_b, [text])

    assert vec_a != vec_b, "the second endpoint silently reused the first endpoint's vectors"
    stats = store.stats()
    assert stats["misses"] == 2 and stats["hits"] == 0, f"expected two misses: {stats}"
    assert stats["size"] == 2, f"expected one entry per vector space: {stats}"
    print("  [PASS] two embed endpoints never share cached vectors")


def test_default_invocation_builds_the_same_arms_as_before():
    """With no second endpoint declared, the arm set and --arms/--offline are untouched."""
    from run_benchmark import build_arm_configs, build_parser, select_arms

    with scoped_env(NAN_API_KEY="sk-test"):
        arms, _ = build_arm_configs(build_parser().parse_args([]), _engine())
        assert list(arms) == [
            "keyword",
            "semantic",
            "engram",
            "engram+vectors",
            "engram+pipeline",
        ], f"the default arm set changed: {list(arms)}"

        offline, _ = build_arm_configs(build_parser().parse_args(["--offline"]), _engine())
        # `--offline` only removes the semantic arm; the LEGO arms are gated on the
        # key alone, so with a key set they still run. That is today's behaviour,
        # pinned here so splitting the arms could not quietly change it.
        assert list(offline) == [
            "keyword",
            "engram",
            "engram+vectors",
            "engram+pipeline",
        ], f"--offline changed: {list(offline)}"

        selected = select_arms(arms, build_parser().parse_args(["--arms", "semantic,keyword"]))
        assert list(selected) == ["keyword", "semantic"], f"--arms changed: {list(selected)}"

        # The fusion mapping moved into a helper; it must still be the historical
        # one, and the keyword recipe must still be a keyword provider.
        from fusion import GatedFusion, RRFFusion, WeightedFusion
        from providers import KeywordProvider

        for name, fusion_type in (
            ("weighted", WeightedFusion),
            ("rrf", RRFFusion),
            ("gated", GatedFusion),
        ):
            retriever = build_arm_configs(
                build_parser().parse_args(["--fusion", name]), _engine()
            )[0]["semantic"]["retriever"]
            assert type(retriever.fusion) is fusion_type, f"--fusion {name} changed"
        keyword_arm = build_arm_configs(
            build_parser().parse_args(["--fusion", "keyword"]), _engine()
        )[0]["semantic"]["retriever"]
        assert isinstance(keyword_arm.provider, KeywordProvider), "--fusion keyword changed"

    with scoped_env():
        offline_no_key, _ = build_arm_configs(
            build_parser().parse_args(["--offline"]), _engine()
        )
        assert list(offline_no_key) == ["keyword"], f"--offline without a key: {list(offline_no_key)}"
    print("  [PASS] default invocation builds the same arms")


def _ab_rows():
    """Two arms, three queries: the first arm ranks the target first, the second doesn't."""
    from run_benchmark import METRICS

    return [
        {
            "arm": arm,
            "query": query,
            "class": "lexical",
            "relevant": [1],
            "retrieved": retrieved,
            "latency_ms": latency,
            "error": None,
            **{name: fn([1], retrieved) for name, fn in METRICS.items()},
        }
        for arm, latency, retrieved in (
            ("semantic", 100.0, [1, 2]),
            ("semantic-b", 10.0, [2, 1]),
        )
        for query in ("q1", "q2", "q3")
    ]


def test_ab_comparison_reuses_the_harness_metrics_and_adds_latency():
    """The two-endpoint table must not be a second metric implementation."""
    from run_benchmark import METRICS, render_ab_comparison, summarize, summarize_ab

    arm_names = ["semantic", "semantic-b"]
    metric_names = list(METRICS)
    rows = _ab_rows()

    report = summarize(rows, arm_names, metric_names, ("lexical",))
    ab = summarize_ab(report, rows, arm_names, metric_names)

    for arm in arm_names:
        for name in metric_names:
            assert ab["arms"][arm][name] == report["arms"][arm][name], (
                f"{arm} {name} must come from summarize(), not be recomputed"
            )
        assert ab["arms"][arm]["latency_p50_ms"] == report["arms"][arm]["p50_latency_ms"]
        assert ab["arms"][arm]["latency_p95_ms"] == report["arms"][arm]["p95_latency_ms"]
    assert ab["arms"]["semantic"]["latency_mean_ms"] == 100.0
    assert ab["arms"]["semantic-b"]["latency_mean_ms"] == 10.0

    table = "\n".join(render_ab_comparison(ab))
    for expected in ("`semantic`", "`semantic-b`", "| recall@1 |", "latency mean", "latency p95"):
        assert expected in table, f"missing {expected!r} in:\n{table}"
    assert "100.0 ms" in table and "10.0 ms" in table, f"latency missing:\n{table}"
    print("  [PASS] A/B comparison reuses metrics and adds latency")


def test_ab_section_reaches_the_report_only_when_both_arms_ran():
    """One run, two embedding endpoints, both described from the providers that ran."""
    from run_benchmark import (
        METRICS,
        attach_ab_comparison,
        build_arm_configs,
        build_parser,
        select_arms,
        summarize,
    )

    metric_names = list(METRICS)
    rows = _ab_rows()
    arm_names = ["semantic", "semantic-b"]

    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        args = build_parser().parse_args(
            ["--embed-base-url-b", "http://127.0.0.1:9999/v1", "--embed-model-b", "model-b"]
        )
        arms, _ = build_arm_configs(args, _engine())
        report = summarize(rows, arm_names, metric_names, ("lexical",))
        assert attach_ab_comparison(report, rows, arms, metric_names) is True

    ab = report["ab_comparison"]["arms"]
    assert ab["semantic"]["embed_base_url"] == "https://embed-a.invalid/v1"
    assert ab["semantic-b"]["embed_base_url"] == "http://127.0.0.1:9999/v1"
    assert ab["semantic-b"]["embed_model"] == "model-b"
    assert ab["semantic"]["cache_identity"] != ab["semantic-b"]["cache_identity"], (
        "two endpoints must be reported under two cache identities"
    )
    assert "ab_comparison" in report and report["ab_comparison"]["arms"]["semantic"]["recall@1"] == 1.0

    # A filtered run that never built the second arm gets no A/B section.
    filtered = select_arms(arms, build_parser().parse_args(["--arms", "semantic"]))
    single = summarize(rows, ["semantic"], metric_names, ("lexical",))
    assert attach_ab_comparison(single, rows, filtered, metric_names) is False
    assert "ab_comparison" not in single
    print("  [PASS] A/B section reaches the report only with both arms")


def test_rerank_depth_flag_reaches_both_semantic_arms():
    """A depth experiment must be one run with one depth, not two edits apart.

    The default is the module's documented 20, so an unflagged run is the run we
    already publish; a flag has to move both embedding arms together, or the A/B
    would compare two pipelines instead of two endpoints.
    """
    from run_benchmark import build_arm_configs, build_parser

    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        default_args = build_parser().parse_args(
            ["--embed-base-url-b", "http://127.0.0.1:9999/v1", "--embed-model-b", "model-b"]
        )
        default_arms, _ = build_arm_configs(default_args, _engine())
        assert default_arms["semantic"]["retriever"].rerank_depth == 20
        assert default_arms["semantic-b"]["retriever"].rerank_depth == 20

        args = build_parser().parse_args(
            [
                "--rerank-depth",
                "7",
                "--embed-base-url-b",
                "http://127.0.0.1:9999/v1",
                "--embed-model-b",
                "model-b",
            ]
        )
        arms, _ = build_arm_configs(args, _engine())

    assert arms["semantic"]["retriever"].rerank_depth == 7
    assert arms["semantic-b"]["retriever"].rerank_depth == 7
    # The LEGO arms reuse the same pipeline; leaving them at the default would
    # make one run report two depths under one flag.
    assert arms["engram+pipeline"]["retriever"].smart_retrieval.rerank_depth == 7
    print("  [PASS] rerank depth reaches every semantic arm")


def test_rerank_depth_experiment_never_overwrites_published_evidence():
    """A non-default depth is an experiment, so it must not publish latest.*."""
    from run_benchmark import build_parser, is_publishing_run

    with scoped_env(NAN_API_KEY="sk-test"):
        full_run = build_parser().parse_args([])
        assert is_publishing_run(full_run, {"keyword", "semantic"}) is True

        depth_run = build_parser().parse_args(["--rerank-depth", "10"])
        assert is_publishing_run(depth_run, {"keyword", "semantic"}) is False, (
            "a depth experiment overwrote the committed ablation"
        )

        subset_run = build_parser().parse_args(["--arms", "semantic"])
        assert is_publishing_run(subset_run, {"keyword", "semantic"}) is False

        ab_run = build_parser().parse_args(["--embed-base-url-b", "http://127.0.0.1:9999/v1"])
        assert is_publishing_run(ab_run, {"keyword", "semantic", "semantic-b"}) is False

        offline_run = build_parser().parse_args(["--offline"])
        assert is_publishing_run(offline_run, {"keyword"}) is False
    print("  [PASS] depth experiments do not publish committed evidence")


def test_aggregate_reports_median_and_spread_across_runs():
    """Three runs are a distribution, not three point estimates to pick from."""
    from aggregate_runs import aggregate, render_markdown

    def report(recall1, p50, arm="semantic"):
        return {
            "ab_comparison": {
                "arms": {
                    arm: {
                        "queries": 75,
                        "recall@1": recall1,
                        "latency_p50_ms": p50,
                    }
                }
            }
        }

    runs = [report(0.60, 400.0), report(0.70, 500.0), report(0.80, 600.0)]
    agg = aggregate(runs)

    assert agg["runs"] == 3
    recall = agg["arms"]["semantic"]["recall@1"]
    assert recall["values"] == [0.60, 0.70, 0.80], recall
    assert recall["median"] == 0.70, recall
    assert recall["min"] == 0.60 and recall["max"] == 0.80, recall
    lat = agg["arms"]["semantic"]["latency_p50_ms"]
    assert (lat["median"], lat["min"], lat["max"]) == (500.0, 400.0, 600.0), lat

    table = "\n".join(render_markdown(agg))
    assert "0.700" in table, table
    assert "0.600" in table and "0.800" in table, table
    assert "3 runs" in table or "Runs: 3" in table, table
    print("  [PASS] repeated runs aggregate to median and min-max spread")


@contextlib.contextmanager
def frozen_metadata_clock():
    """Freeze the one nondeterministic field of a run, so two runs can be compared.

    ``metadata.generated_at`` is the only value in the artifacts that changes
    between two identical runs; everything else a stub feeds is fixed. Freezing
    it is what makes "the same run writes the same bytes" testable at all.
    """
    import run_benchmark as rb

    saved = rb.time

    class Frozen:
        def __getattr__(self, name):
            return getattr(saved, name)

        @staticmethod
        def strftime(fmt):
            return "2026-01-01T00:00:00+0000"

    rb.time = Frozen()
    try:
        yield
    finally:
        rb.time = saved


@contextlib.contextmanager
def stubbed_main(results_dir, run_arm_impl):
    """``main()`` with the transport, the engine, the bootstrap and the output dir stubbed.

    No test in this file touches the network: ``run_arm`` never reaches a provider,
    and ``EngramEngine`` is replaced because main() uses it only for its local
    ceiling. ``results_dir`` is redirected so a test never writes ``bench/results``.
    """
    import run_benchmark as rb

    class StubEngine:
        def __init__(self, path):
            pass

        def search(self, query, k=10):
            return []

    class Stub:
        argv = []

        def result(self):
            sys.argv = list(self.argv)
            return rb.main()

    saved = (sys.argv, rb.run_arm, rb.EngramEngine, rb.RESULTS_DIR, rb.bootstrap_metrics)
    rb.EngramEngine = StubEngine
    rb.run_arm = run_arm_impl
    rb.bootstrap_metrics = lambda *args, **kwargs: {}
    rb.RESULTS_DIR = Path(results_dir)
    try:
        yield Stub()
    finally:
        (
            sys.argv,
            rb.run_arm,
            rb.EngramEngine,
            rb.RESULTS_DIR,
            rb.bootstrap_metrics,
        ) = saved


def _recording_bucket():
    """A bucket that records how often it was asked to spend a token."""

    class RecordingBucket:
        def __init__(self):
            self.takes = 0

        def take(self):
            self.takes += 1
            return 0.0

    return RecordingBucket()


def test_rpm_is_parsed_from_flag_then_environment():
    """A budget on by default, below the cap, and movable without editing code."""
    from rate_limit import DEFAULT_RPM, RPM_ENV_VAR, resolve_rpm
    from run_benchmark import BENCH_DIR, build_parser

    assert 0 < DEFAULT_RPM < 60, (
        f"the default must stay below the documented 60 rpm cap and above off: {DEFAULT_RPM}"
    )

    with scoped_env():
        assert resolve_rpm(build_parser().parse_args([])) == DEFAULT_RPM
    with scoped_env(**{RPM_ENV_VAR: "7"}):
        assert resolve_rpm(build_parser().parse_args([])) == 7, "environment fallback lost"
        assert resolve_rpm(build_parser().parse_args(["--rpm", "5"])) == 5, (
            "a flag must win over the environment"
        )
    with scoped_env(**{RPM_ENV_VAR: "not-a-number"}):
        try:
            resolve_rpm(build_parser().parse_args([]))
        except SystemExit as exc:
            assert RPM_ENV_VAR in str(exc) and "integer" in str(exc), f"unhelpful: {exc}"
        else:
            raise AssertionError("a non-numeric rate must be refused, not guessed")
    with scoped_env():
        for argv in (["--rpm", "-1"], ["--rpm", "0.5"]):
            try:
                resolve_rpm(build_parser().parse_args(argv))
            except SystemExit:
                continue
            raise AssertionError(f"{argv} must be refused, not silently reinterpreted")

    # The documented default has to be where the human looks for it.
    readme = (BENCH_DIR / "README.md").read_text(encoding="utf-8")
    assert RPM_ENV_VAR in readme, f"{RPM_ENV_VAR} is undocumented in bench/README.md"
    assert str(DEFAULT_RPM) in readme, f"the default ({DEFAULT_RPM}) is undocumented"
    assert "lowered from 20" in readme, (
        "the README must say why the default is what it is: it was lowered after a "
        "real run throttled at 20 rpm"
    )
    print("  [PASS] --rpm parses flag, then environment, then the documented default")


def test_one_budget_governs_every_remote_arm():
    """One shared rate for the run, one counter per arm."""
    from rate_limit import RequestBudget
    from run_benchmark import build_arm_configs, build_parser

    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        arms, _ = build_arm_configs(build_parser().parse_args(["--rpm", "12"]), _engine())

    semantic = arms["semantic"]["retriever"].provider
    lego = arms["engram+pipeline"]["retriever"].provider
    for provider in (semantic, lego):
        assert isinstance(provider.budget, RequestBudget), f"unpaced provider: {provider!r}"
        assert provider.budget.rpm == 12, f"the flag did not reach the budget: {provider.budget.rpm}"
    assert semantic.budget.bucket is lego.budget.bucket, (
        "every arm must spend from the one account budget, not a private one"
    )
    assert semantic.budget is not lego.budget, (
        "counters must stay per arm, otherwise a 429 is attributed to the wrong column"
    )

    # The LEGO arms used to fall back to an auto-selected, unpaced provider.
    with scoped_env(NAN_API_KEY="sk-test"):
        offline_arms, _ = build_arm_configs(build_parser().parse_args(["--offline"]), _engine())
    from rate_limit import DEFAULT_RPM

    assert offline_arms["engram+pipeline"]["retriever"].provider.budget.rpm == DEFAULT_RPM, (
        "a LEGO arm without an explicit provider escapes the budget"
    )
    # A throttle stops the run unless it is explicitly allowed to continue.
    assert offline_arms["engram+pipeline"]["retriever"].provider.budget.continue_on_throttle is False
    with scoped_env(NAN_API_KEY="sk-test"):
        forcing_arms, _ = build_arm_configs(
            build_parser().parse_args(["--continue-on-throttle"]), _engine()
        )
    assert forcing_arms["engram+pipeline"]["retriever"].provider.budget.continue_on_throttle is True
    print("  [PASS] one budget governs every remote arm")


def test_token_bucket_allows_a_burst_then_paces():
    """A virtual clock: no test in this file ever sleeps."""
    from rate_limit import TokenBucket

    class Clock:
        def __init__(self):
            self.now = 0.0
            self.sleeps = []

        def time(self):
            return self.now

        def sleep(self, seconds):
            self.sleeps.append(seconds)
            self.now += seconds

    clock = Clock()
    bucket = TokenBucket(60, burst=3, clock=clock.time, sleep=clock.sleep)

    assert [bucket.take() for _ in range(3)] == [0.0, 0.0, 0.0], "the burst must be free"
    assert clock.sleeps == [], f"a burst must not sleep: {clock.sleeps}"
    assert bucket.take() == 1.0, "60 rpm is one request per second once the burst is spent"
    assert clock.sleeps == [1.0], f"unexpected shortening: {clock.sleeps}"
    assert bucket.take() == 1.0, "the next call waits for its own token, not zero"

    slow = TokenBucket(20, clock=clock.time, sleep=clock.sleep)
    assert slow.take() == 0.0
    assert slow.take() == 3.0, "20 rpm is one request every three seconds"
    print("  [PASS] the bucket allows a burst, then paces")


def test_loopback_endpoints_are_never_paced():
    """A local server has no shared budget; delaying it distorts latency."""
    from rate_limit import RequestBudget, is_loopback_endpoint
    from run_benchmark import PacedNaNProvider

    for url in (
        "http://127.0.0.1:9999/v1",
        "http://127.0.1.1/v1",
        "http://localhost:8000/v1",
        "http://[::1]:9999/v1",
    ):
        assert is_loopback_endpoint(url) is True, f"{url} is loopback and must not be paced"
    for url in (
        "https://api.nan.builders/v1",
        "http://127.0.0.1.nan.builders/v1",
        "https://localhost.example.com/v1",
        "http://192.168.1.9:8000/v1",
        "not-a-url",
    ):
        assert is_loopback_endpoint(url) is False, f"{url} is not loopback: host only, no name matching"

    bucket = _recording_bucket()
    budget = RequestBudget(rpm=1, bucket=bucket)
    provider = PacedNaNProvider(budget=budget)
    provider._send = lambda *a, **k: {"ok": True}

    provider._request(
        "POST", "/embeddings", {}, base_url="http://127.0.0.1:9999/v1", api_key="k", capability="embed"
    )
    assert bucket.takes == 0, "the local endpoint was delayed by a budget it does not share"

    provider._request(
        "POST", "/rerank", {}, base_url="https://api.nan.builders/v1", api_key="k", capability="rerank"
    )
    assert bucket.takes == 1, "the remote call must spend from the shared budget"
    print("  [PASS] loopback endpoints bypass pacing")


def test_a_429_is_recorded_never_swallowed():
    """A throttled run is not a measurement, so it must not look like one."""
    import urllib.error

    from rate_limit import RequestBudget, RequestThrottled
    from run_benchmark import PacedNaNProvider

    def throttled(method, path, body, *, base_url, api_key, capability):
        raise urllib.error.HTTPError(base_url + path, 429, "Too Many Requests", {}, None)

    def failed(method, path, body, *, base_url, api_key, capability):
        raise urllib.error.HTTPError(base_url + path, 500, "Server Error", {}, None)

    def call(provider, capability="rerank"):
        return provider._request(
            "POST",
            "/x",
            {},
            base_url="https://api.nan.builders/v1",
            api_key="k",
            capability=capability,
        )

    # Default: the first 429 is counted, raised, and ends the run.
    budget = RequestBudget(rpm=0)  # off: this test observes counting, not pacing
    provider = PacedNaNProvider(budget=budget)
    provider._send = throttled
    try:
        call(provider)
    except urllib.error.HTTPError as exc:
        assert exc.code == 429
    else:
        raise AssertionError("a 429 must not be swallowed")
    assert budget.throttles == {"rerank": 1}, f"unexpected counts: {budget.throttles}"
    try:
        call(provider)
    except RequestThrottled:
        pass
    else:
        raise AssertionError("a halted budget sent another request")
    assert budget.throttles == {"rerank": 1}, "a request that was not sent was counted"

    # Per-capability counts only accumulate when the run was allowed to continue.
    forcing = RequestBudget(rpm=0, continue_on_throttle=True)
    forcing_provider = PacedNaNProvider(budget=forcing)
    forcing_provider._send = throttled
    for capability in ("embed", "rerank", "rerank"):
        try:
            call(forcing_provider, capability)
        except urllib.error.HTTPError as exc:
            assert exc.code == 429
        else:
            raise AssertionError("a 429 must not be swallowed")
    assert forcing.throttles == {"embed": 1, "rerank": 2}, forcing.throttles
    assert forcing.total == 3, forcing.total
    assert forcing_provider.max_retries == 0, (
        "the bench must not retry a throttle: the retry hides the 429 and spends the shared budget"
    )

    forcing_provider._send = failed
    try:
        call(forcing_provider)
    except urllib.error.HTTPError:
        pass
    assert forcing.total == 3, "a 500 is a failure, not a throttle"
    print("  [PASS] a 429 is counted, re-raised and (by default) ends the run")


def test_throttling_reaches_the_summary_the_json_and_the_ab_table():
    """Recorded once, reported everywhere: printed, JSON and the A/B table."""
    from run_benchmark import (
        METRICS,
        attach_ab_comparison,
        build_arm_configs,
        build_parser,
        render_ab_comparison,
        render_markdown,
        summarize,
        throttle_notice,
        throttling_report,
    )

    arm_names = ["semantic", "semantic-b"]
    metric_names = list(METRICS)
    rows = _ab_rows()

    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        args = build_parser().parse_args(
            [
                "--rpm",
                "6",
                "--embed-base-url-b",
                "http://127.0.0.1:9999/v1",
                "--embed-model-b",
                "model-b",
            ]
        )
        arms, _ = build_arm_configs(args, _engine())

    arms["semantic"]["retriever"].provider.budget.note_throttle("rerank")
    arms["semantic"]["retriever"].provider.budget.note_throttle("rerank")
    arms["semantic-b"]["retriever"].provider.budget.note_throttle("embed")

    report = summarize(rows, arm_names, metric_names, ("lexical",))
    report["throttling"] = throttling_report(arms, 6)
    assert attach_ab_comparison(report, rows, arms, metric_names) is True
    # What main() adds before rendering; render_markdown describes a full report.
    report["metadata"] = {
        "corpus_size": 70,
        "query_count": 3,
        "top_k": 10,
        "offline": False,
        "fusion": None,
        "rerank_depth": 20,
        "rpm": 6,
        "classes": {"lexical": 3, "paraphrase": 0, "conceptual": 0},
        "generated_at": "2026-01-01T00:00:00+0000",
        "command": "run_benchmark.py --rpm 6",
    }

    assert report["throttling"] == {
        "rpm": 6,
        "total": 3,
        "continued": False,
        "arms": {
            "semantic": {"rerank": 2},
            "semantic-b": {"embed": 1},
            "engram+vectors": {},
            "engram+pipeline": {},
        },
    }, f"per-arm counts lost or shared: {report['throttling']}"

    serialized = json.dumps(report, indent=2)
    assert '"throttling"' in serialized and '"total": 3' in serialized, (
        "a throttled run must carry its count into the JSON artifacts"
    )

    table = "\n".join(render_ab_comparison(report["ab_comparison"]))
    assert "429" in table, table
    assert report["ab_comparison"]["arms"]["semantic"]["throttled"] == 2
    assert report["ab_comparison"]["arms"]["semantic-b"]["throttled"] == 1

    markdown = render_markdown(report)
    assert "429" in markdown and "not a measurement" in markdown, markdown

    notice = throttle_notice(report)
    assert "3" in notice and "semantic" in notice and "semantic-b" in notice, notice
    assert throttle_notice({"throttling": {"rpm": 20, "total": 0, "arms": {}}}) == "", (
        "an unthrottled run must not print a throttle line"
    )

    # A throttled run may not overwrite the published ablation or the committed
    # A/B evidence: it goes to the git-ignored scratch artifacts instead.
    from run_benchmark import results_slug_for

    assert results_slug_for(report, publish=True) == "scratch", (
        "a throttled run claimed the published slots"
    )
    assert results_slug_for(report, publish=False) == "scratch"
    clean = {"throttling": {"rpm": 6, "total": 0, "arms": {}}, "ab_comparison": {}}
    assert results_slug_for(clean, publish=False) == "ab", "an unthrottled A/B still writes ab.*"
    assert results_slug_for(clean, publish=True) == "latest"
    print("  [PASS] throttling reaches the summary, the JSON and the A/B table")


def test_aggregate_refuses_a_throttled_run_unless_forced():
    """Folding degraded rows into a distribution is how a non-measurement ships."""
    import tempfile
    from pathlib import Path

    from aggregate_runs import aggregate, main as aggregate_main, render_markdown as render_agg

    def report(recall, throttled=0):
        return {
            "throttling": {
                "rpm": 20,
                "total": throttled,
                "arms": {"semantic": {"rerank": throttled}} if throttled else {},
            },
            "ab_comparison": {
                "arms": {
                    "semantic": {
                        "recall@1": recall,
                        "embed_base_url": "https://a.invalid/v1",
                        "embed_model": "m",
                        "cache_identity": "nan:m:https://a.invalid/v1",
                    }
                }
            },
        }

    assert aggregate([report(0.6), report(0.7)])["runs"] == 2

    dirty = [report(0.6), report(0.4, throttled=3)]
    try:
        aggregate(dirty)
    except ValueError as exc:
        assert "429" in str(exc) and "run 2" in str(exc), f"unhelpful refusal: {exc}"
    else:
        raise AssertionError("a run that saw 429 was folded into a distribution")

    forced = aggregate(dirty, force=True)
    assert forced["arms"]["semantic"]["recall@1"]["values"] == [0.6, 0.4]
    assert forced["throttled"] == [(2, 3)], f"the forced aggregate must still say why: {forced}"
    warning = "\n".join(render_agg(forced))
    assert "429" in warning, warning

    with tempfile.TemporaryDirectory() as tmp:
        paths = []
        for index, item in enumerate(dirty):
            path = Path(tmp) / f"run-{index + 1}.json"
            path.write_text(json.dumps(item), encoding="utf-8")
            paths.append(str(path))
        with contextlib.redirect_stdout(io.StringIO()) as out:
            assert aggregate_main(paths) == 2, "the CLI must refuse a throttled run"
            assert "429" in out.getvalue()
        with contextlib.redirect_stdout(io.StringIO()) as out:
            assert aggregate_main([*paths, "--force"]) == 0, "--force must be the explicit opt-in"
            assert "429" in out.getvalue(), "forcing must still warn"
    print("  [PASS] a throttled run is refused unless forced")


def test_requests_are_counted_per_arm_and_capability():
    """The reranker is one call per query: that count is what decides a run fits."""
    from rate_limit import RequestBudget
    from run_benchmark import (
        METRICS,
        PacedNaNProvider,
        attach_ab_comparison,
        build_arm_configs,
        build_parser,
        render_ab_comparison,
        requests_report,
        summarize,
    )

    budget = RequestBudget(rpm=0)
    provider = PacedNaNProvider(budget=budget)
    provider._send = lambda *a, **k: {"ok": True}
    for capability, base_url in (
        ("embed", "http://127.0.0.1:9999/v1"),  # local: counted, but unpaced
        ("embed", "https://api.nan.builders/v1"),
        ("rerank", "https://api.nan.builders/v1"),
    ):
        provider._request("POST", "/x", {}, base_url=base_url, api_key="k", capability=capability)

    assert budget.requests == {"embed": 2, "rerank": 1}, budget.requests
    assert budget.paced_requests == {"embed": 1, "rerank": 1}, budget.paced_requests
    assert (budget.request_total, budget.paced_total) == (3, 2)

    # No credential means no request, so it must not be counted as one. This uses
    # the real transport, which raises the credential error before any I/O.
    bare = PacedNaNProvider(budget=budget)
    try:
        bare._request(
            "POST",
            "/embeddings",
            {},
            base_url="https://api.nan.builders/v1",
            api_key=None,
            capability="embed",
        )
    except ValueError as exc:
        assert "credential" in str(exc), exc
    else:
        raise AssertionError("a missing credential must still raise")
    assert budget.requests == {"embed": 2, "rerank": 1}, (
        f"a call that was never made was counted: {budget.requests}"
    )

    arm_names = ["semantic", "semantic-b"]
    metric_names = list(METRICS)
    rows = _ab_rows()
    with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
        arms, _ = build_arm_configs(
            build_parser().parse_args(
                ["--embed-base-url-b", "http://127.0.0.1:9999/v1", "--embed-model-b", "model-b"]
            ),
            _engine(),
        )
    semantic = arms["semantic"]["retriever"].provider.budget
    semantic.note_request("embed", paced=True)
    semantic.note_request("rerank", paced=True)

    report = summarize(rows, arm_names, metric_names, ("lexical",))
    report["requests"] = requests_report(arms, 20)
    assert attach_ab_comparison(report, rows, arms, metric_names) is True

    assert report["ab_comparison"]["arms"]["semantic"]["requests"] == {"embed": 1, "rerank": 1}
    assert report["ab_comparison"]["arms"]["semantic-b"]["requests"] == {}, (
        "an arm that sent nothing must report nothing, not inherit its sibling's cost"
    )
    assert report["requests"]["embed_requests"] == 1
    assert report["requests"]["rerank_requests"] == 1
    assert report["requests"]["arms"]["semantic"]["paced_requests"] == {"embed": 1, "rerank": 1}

    table = "\n".join(render_ab_comparison(report["ab_comparison"]))
    assert "embed requests" in table and "rerank requests" in table, table
    assert '"requests": {' in json.dumps(report), "per-arm cost must reach the JSON artifacts"
    print("  [PASS] requests are counted per arm and per capability")


def test_run_cost_is_estimated_before_it_is_spent():
    """A plan first: how many calls, and how long pacing makes the run."""
    from run_benchmark import (
        build_arm_configs,
        build_parser,
        estimate_line,
        estimate_run,
        select_arms,
    )

    with scoped_env(
        NAN_API_KEY="sk-test",
        NAN_BASE_URL="https://embed-a.invalid/v1",
        NAN_EMBED_API_KEY_B="local-key",
    ):
        args = build_parser().parse_args(
            [
                "--rpm",
                "20",
                "--arms",
                "semantic,semantic-b",
                "--embed-base-url-b",
                "http://127.0.0.1:9999/v1",
                "--embed-model-b",
                "model-b",
            ]
        )
        arms, _ = build_arm_configs(args, _engine())
    arms = select_arms(arms, args)

    est = estimate_run(arms, query_count=75, corpus_size=70, rpm=20)
    # One doc-embedding chunk (70 docs fit one request of 100) + one embed per
    # query, and the reranker is one call per query.
    assert est["arms"]["semantic"] == {
        "embed": 76,
        "rerank": 75,
        "paced_embed": 76,
        "paced_rerank": 75,
    }, est["arms"]["semantic"]
    # The local embeddings arm is counted but costs no shared budget.
    assert est["arms"]["semantic-b"] == {
        "embed": 76,
        "rerank": 75,
        "paced_embed": 0,
        "paced_rerank": 75,
    }, est["arms"]["semantic-b"]
    assert est["embed_requests"] == 152 and est["rerank_requests"] == 150
    assert est["requests"] == 302 and est["paced_requests"] == 226
    assert est["estimated_minutes"] == 226 / 20, (
        "226 paced calls at 20/minute is ~11.3 minutes"
    )

    line = estimate_line(est)
    for expected in ("302", "152", "150", "11.3", "20 rpm"):
        assert expected in line, f"missing {expected!r} in {line!r}"
    print("  [PASS] run cost is estimated before it is spent")


def test_the_estimate_gates_a_run_that_exceeds_the_window():
    """Over the window is not an error to swallow: it needs an explicit yes."""
    import run_benchmark as rb
    from run_benchmark import exceeds_budget_window

    assert exceeds_budget_window({"estimated_minutes": 11.3}, 30) is False
    assert exceeds_budget_window({"estimated_minutes": 31.0}, 30) is True
    assert exceeds_budget_window({"estimated_minutes": 0.0}, 30) is False

    calls = []
    saved = (sys.argv, rb.run_arm)

    def explode(*args, **kwargs):
        calls.append(args)
        raise AssertionError("a refused run sent a request")

    rb.run_arm = explode
    try:
        sys.argv = ["run_benchmark.py", "--rpm", "20", "--max-minutes", "1"]
        with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
            with contextlib.redirect_stdout(io.StringIO()) as out:
                assert rb.main() == 2, "an over-budget run must not start"
    finally:
        rb.run_arm = saved[1]
        sys.argv = saved[0]

    text = out.getvalue()
    assert calls == [], "the gate let a request through"
    assert "estimate:" in text, text
    assert "--allow-long-run" in text, f"the refusal must name the way forward: {text}"

    # The knobs it takes to act on that refusal have to be documented.
    from rate_limit import DEFAULT_MAX_RUN_MINUTES, MAX_MINUTES_ENV_VAR

    readme = (rb.BENCH_DIR / "README.md").read_text(encoding="utf-8")
    for expected in ("--dry-run", "--allow-long-run", MAX_MINUTES_ENV_VAR, f"{DEFAULT_MAX_RUN_MINUTES:g}"):
        assert expected in readme, f"{expected!r} is undocumented in bench/README.md"
    print("  [PASS] the estimate gates an over-budget run before the first call")


def test_dry_run_prints_the_plan_and_spends_nothing():
    """What someone uses to decide *when* to run: plan, hosts, no secrets, no calls."""
    import run_benchmark as rb

    calls = []
    saved = (sys.argv, rb.run_arm, rb.RESULTS_DIR)
    with tempfile.TemporaryDirectory() as tmp:

        def explode(*args, **kwargs):
            calls.append(args)
            raise AssertionError("a dry run sent a request")

        rb.run_arm = explode
        rb.RESULTS_DIR = Path(tmp)
        try:
            sys.argv = [
                "run_benchmark.py",
                "--dry-run",
                "--rpm",
                "20",
                "--embed-base-url-b",
                "http://127.0.0.1:9999/v1",
                "--embed-model-b",
                "model-b",
            ]
            with scoped_env(
                NAN_API_KEY="sk-test",
                NAN_BASE_URL="https://embed-a.invalid/v1",
                NAN_EMBED_API_KEY_B="local-key",
            ):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    assert rb.main() == 0, "a dry run must succeed without a credential being spent"
        finally:
            rb.run_arm = saved[1]
            rb.RESULTS_DIR = saved[2]
            sys.argv = saved[0]

        text = out.getvalue()
        assert calls == [], "the dry run reached the request loop"
        assert "dry run" in text, text
        assert "embed-a.invalid" in text and "127.0.0.1:9999" in text, text
        assert "sk-test" not in text and "local-key" not in text, (
            f"a credential leaked into the dry run: {text}"
        )
        assert "estimate:" in text and "budget window" in text, text
        assert list(Path(tmp).iterdir()) == [], "a dry run wrote artifacts"
    print("  [PASS] dry run prints the plan and spends nothing")


def test_main_records_the_cost_and_publishes_only_a_clean_run():
    """The artifacts must carry the cost, and a throttled run must not publish."""
    import run_benchmark as rb

    class StubEngine:
        def __init__(self, path):
            pass

        def search(self, query, k=10):
            return []

    throttle_arm = {"name": None}

    def fake_run_arm(arm, retriever, query, candidates, top_k):
        budget = getattr(getattr(retriever, "provider", None), "budget", None)
        if budget is not None:
            budget.note_request("rerank", paced=True)
            if arm == throttle_arm["name"]:
                budget.note_throttle("rerank")
        return [1], 1.0

    saved = (sys.argv, rb.run_arm, rb.EngramEngine, rb.RESULTS_DIR, rb.bootstrap_metrics)
    rb.EngramEngine = StubEngine
    rb.run_arm = fake_run_arm
    rb.bootstrap_metrics = lambda *a, **k: {}
    with tempfile.TemporaryDirectory() as tmp:
        rb.RESULTS_DIR = Path(tmp)
        try:
            with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
                sys.argv = ["run_benchmark.py", "--rpm", "0"]
                with contextlib.redirect_stdout(io.StringIO()):
                    assert rb.main() == 0
                clean = json.loads((Path(tmp) / "summary.json").read_text(encoding="utf-8"))
                assert (Path(tmp) / "latest.md").exists()

                assert clean["requests"]["rerank_requests"] > 0, clean.get("requests")
                assert clean["estimate"]["rerank_requests"] > 0, clean.get("estimate")
                assert clean["metadata"]["rpm"] == 0

                # Same run, one arm throttled: it must not overwrite what published,
                # and it must stop instead of collecting more violations.
                throttle_arm["name"] = "semantic"
                sys.argv = ["run_benchmark.py", "--rpm", "0"]
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    assert rb.main() == rb.EXIT_THROTTLED, (
                        "a throttled run reported success"
                    )
                assert "throttle:" in out.getvalue(), out.getvalue()
                assert "abort" in out.getvalue().lower(), out.getvalue()
                assert (Path(tmp) / "scratch-summary.json").exists(), (
                    "a throttled run overwrote the published artifact"
                )
                scratch = json.loads(
                    (Path(tmp) / "scratch-summary.json").read_text(encoding="utf-8")
                )
                assert scratch["throttling"]["total"] > 0
                published = json.loads((Path(tmp) / "summary.json").read_text(encoding="utf-8"))
                assert published["throttling"]["total"] == 0, (
                    "the published artifact was replaced by a throttled run"
                )
        finally:
            (
                sys.argv,
                rb.run_arm,
                rb.EngramEngine,
                rb.RESULTS_DIR,
                rb.bootstrap_metrics,
            ) = saved
    print("  [PASS] artifacts carry the cost; a throttled run publishes nothing")


def _per_query_run(results_dir, fake_run_arm):
    """One stubbed run: the full report and the summary bytes it wrote."""
    with stubbed_main(results_dir, fake_run_arm) as stub:
        stub.argv = ["run_benchmark.py", "--rpm", "0"]
        with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://embed-a.invalid/v1"):
            with contextlib.redirect_stdout(io.StringIO()):
                assert stub.result() == 0, "the stubbed run did not finish cleanly"
    return (
        json.loads((Path(results_dir) / "latest.json").read_text(encoding="utf-8")),
        (Path(results_dir) / "summary.json").read_bytes(),
    )


def test_the_full_report_carries_a_per_query_record_for_every_arm_and_query():
    """A ranking nobody stored cannot be paired against another arm afterwards.

    The full report is the only place a per-query record may appear: the summary
    is small enough to commit, and a paired test has to be possible from the run
    that was already executed, without spending the budget again.
    """
    from run_benchmark import BENCH_DIR, load_jsonl, recall_at_k

    queries = load_jsonl(BENCH_DIR / "queries.jsonl")
    failing = {"arm": "semantic", "query": queries[0]["query"]}

    def fake_run_arm(arm, retriever, query, candidates, top_k):
        # A deterministic ranking that differs per arm, so a paired comparison
        # between two arms has something real to compare.
        ids = [
            c["id"]
            for c in sorted(candidates, key=lambda c: (-c["keyword_score"], c["id"]))
        ]
        if arm != "keyword":
            shift = max(1, len(ids) // 3)
            ids = ids[shift:] + ids[:shift]
        if (arm, query) == (failing["arm"], failing["query"]):
            raise RuntimeError("provider exploded")
        return ids[:top_k], 1.0

    with frozen_metadata_clock():
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryDirectory() as again:
            full, summary_bytes = _per_query_run(tmp, fake_run_arm)
            repeat, repeat_summary = _per_query_run(again, fake_run_arm)

    # 1. Every (arm, query) pair, in the full report only.
    records = full["per_query"]
    arms = list(full["arms"])
    assert len(records) == len(arms) * len(queries), (
        f"expected one record per (arm, query): {len(records)} != "
        f"{len(arms)} x {len(queries)}"
    )
    assert {(r["arm"], r["query"]) for r in records} == {
        (a, q["query"]) for a in arms for q in queries
    }, "a query or an arm is missing from per_query"

    # 2. The shape: ids and ranks, never document contents.
    expected_keys = {"arm", "query", "class", "relevant", "retrieved", "latency_ms", "error"}
    class_of = {q["query"]: q["class"] for q in queries}
    relevant_of = {q["query"]: q["relevant_ids"] for q in queries}
    top_k = full["metadata"]["top_k"]
    for record in records:
        assert set(record) == expected_keys, f"unexpected record shape: {sorted(record)}"
        assert record["class"] == class_of[record["query"]], record
        assert record["relevant"] == relevant_of[record["query"]], record
        assert isinstance(record["retrieved"], list), record
        assert len(record["retrieved"]) <= top_k, record
        assert all(isinstance(i, int) for i in record["retrieved"]), record
        assert not any("content" in key or "title" in key for key in record), record

    # 3. The record is enough to recompute the aggregate, for any k, without
    #    re-running -- and it excludes the rows the aggregate excludes (errors).
    def recompute(arm, k):
        values = [
            recall_at_k(r["relevant"], r["retrieved"], k)
            for r in records
            if r["arm"] == arm and not r["error"]
        ]
        return statistics.fmean(values)

    for arm in arms:
        for k in (1, 5, 10):
            metric = f"recall@{k}"
            assert math.isclose(recompute(arm, k), full["arms"][arm][metric], abs_tol=1e-12), (
                f"{arm} {metric}: recomputed {recompute(arm, k)} != aggregate "
                f"{full['arms'][arm][metric]}"
            )

    # A failed arm/query keeps its record: a silently dropped row is a clean run
    # that never happened.
    failures = [r for r in records if r["error"]]
    assert len(failures) == 1, f"the failed row vanished or multiplied: {failures}"
    assert failures[0]["arm"] == failing["arm"]
    assert failures[0]["query"] == failing["query"]
    assert "provider exploded" in failures[0]["error"], failures[0]
    assert failures[0]["retrieved"] == [], failures[0]

    # 4. The pooling listing it sits next to still means what it did: the ids an
    #    arm retrieved that the ground truth never judged (a failed row adds none).
    pool_of = {}
    for record in records:
        pool_of.setdefault(record["query"], set()).update(record["retrieved"])
    expected_pooling = {
        query: {i for i in ids if i not in set(relevant_of[query])}
        for query, ids in pool_of.items()
    }
    expected_pooling = {q: ids for q, ids in expected_pooling.items() if ids}
    assert {
        item["query"]: set(item["unjudged_ids"]) for item in full["pooling_report"]
    } == expected_pooling, "the pooling report stopped being retrieved-minus-relevant"
    assert full["total_unjudged_count"] == sum(
        len(ids) for ids in expected_pooling.values()
    ), full["total_unjudged_count"]

    # 5. summary.json is unchanged by the new section: absent from it, and two
    #    identical runs write it byte for byte.
    summary = json.loads(summary_bytes)
    assert "per_query" not in summary, "the summary grew a per-query listing"
    assert b'"per_query"' not in summary_bytes
    assert summary_bytes == repeat_summary, "the same run wrote two different summaries"
    assert "per_query" in repeat, "the full report lost its per-query section"
    expected_summary = {
        k: v for k, v in full.items() if k not in ("per_query", "pooling_report")
    }
    assert (
        json.dumps(expected_summary, indent=2, ensure_ascii=False).encode() == summary_bytes
    ), "summary.json is no longer the full report minus per_query/pooling_report"
    print("  [PASS] the full report carries a per-query record for every arm and query")


def test_the_budget_halts_after_the_first_429():
    """Counting a violation while continuing to violate is not respect for a budget."""
    import urllib.error

    from rate_limit import RequestBudget, RequestThrottled
    from run_benchmark import PacedNaNProvider

    budget = RequestBudget(rpm=0)
    provider = PacedNaNProvider(budget=budget)
    sent = []

    def throttles_second(method, path, body, *, base_url, api_key, capability):
        sent.append(capability)
        if len(sent) == 2:
            raise urllib.error.HTTPError(base_url + path, 429, "Too Many Requests", {}, None)
        return {"ok": True}

    provider._send = throttles_second
    outcomes = []
    for _ in range(4):
        try:
            provider._request(
                "POST",
                "/x",
                {},
                base_url="https://api.nan.builders/v1",
                api_key="k",
                capability="rerank",
            )
            outcomes.append("sent")
        except (urllib.error.HTTPError, RequestThrottled) as exc:
            outcomes.append(type(exc).__name__)

    assert sent == ["rerank", "rerank"], f"requests issued after the first 429: {sent}"
    assert budget.requests == {"rerank": 2}, budget.requests
    assert budget.throttles == {"rerank": 1}, budget.throttles
    assert budget.halted is True
    assert outcomes == ["sent", "HTTPError", "RequestThrottled", "RequestThrottled"], outcomes

    # The only way to keep sending is to say so.
    forced = RequestBudget(rpm=0, continue_on_throttle=True)
    forcing = PacedNaNProvider(budget=forced)
    attempts = []

    def always_throttles(method, path, body, *, base_url, api_key, capability):
        attempts.append(capability)
        raise urllib.error.HTTPError(base_url + path, 429, "Too Many Requests", {}, None)

    forcing._send = always_throttles
    for _ in range(3):
        try:
            forcing._request(
                "POST", "/x", {}, base_url="https://api.nan.builders/v1", api_key="k",
                capability="rerank",
            )
        except urllib.error.HTTPError:
            pass
    assert len(attempts) == 3, attempts
    assert forced.throttles == {"rerank": 3}, forced.throttles
    assert forced.halted is False
    print("  [PASS] the budget halts after the first 429")


def test_main_aborts_the_run_on_the_first_429():
    """The first 429 ends the run: scratch artifacts, an explanation, its own code."""
    import run_benchmark as rb

    calls = []

    def fake_run_arm(arm, retriever, query, candidates, top_k):
        calls.append((arm, query))
        budget = getattr(getattr(retriever, "provider", None), "budget", None)
        if budget is not None:
            budget.note_request("rerank", paced=True)
            if arm == "semantic":
                budget.note_throttle("rerank")
        return [1], 1.0

    with tempfile.TemporaryDirectory() as tmp:
        with stubbed_main(tmp, fake_run_arm) as stub:
            stub.argv = ["run_benchmark.py", "--rpm", "0"]
            with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://api.nan.builders/v1"):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    rc = stub.result()

        text = out.getvalue()
        assert rc == rb.EXIT_THROTTLED == 3, f"a throttled run must not report success: {rc}"
        # keyword and semantic ran for the first query; nothing after the 429 did.
        assert [arm for arm, _ in calls] == ["keyword", "semantic"], calls
        assert not (Path(tmp) / "summary.json").exists(), "a throttled run published"
        scratch = json.loads((Path(tmp) / "scratch-summary.json").read_text(encoding="utf-8"))
        assert scratch["aborted"] == {
            "reason": "throttled",
            "queries_completed": 0,
            "queries_attempted": 1,
            "queries_total": 75,
        }, scratch["aborted"]
        assert scratch["throttling"]["total"] == 1, scratch["throttling"]
        assert scratch["throttling"]["continued"] is False
        assert "abort" in text.lower() and "not a measurement" in text, text
    print("  [PASS] the first 429 ends the run")


def test_continue_on_throttle_is_opt_in_and_still_not_a_measurement():
    """Forcing the run must not launder it into evidence."""
    import run_benchmark as rb
    from aggregate_runs import aggregate

    calls = []

    def fake_run_arm(arm, retriever, query, candidates, top_k):
        calls.append((arm, query))
        budget = getattr(getattr(retriever, "provider", None), "budget", None)
        if budget is not None:
            budget.note_request("rerank", paced=True)
            if arm == "semantic":
                budget.note_throttle("rerank")
        return [1], 1.0

    with tempfile.TemporaryDirectory() as tmp:
        with stubbed_main(tmp, fake_run_arm) as stub:
            stub.argv = ["run_benchmark.py", "--rpm", "0", "--continue-on-throttle"]
            with scoped_env(NAN_API_KEY="sk-test", NAN_BASE_URL="https://api.nan.builders/v1"):
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    rc = stub.result()

        assert rc == rb.EXIT_THROTTLED, "a throttled run is never a success, forced or not"
        assert len(calls) == 5 * 75, f"the forced run did not finish: {len(calls)} calls"
        assert not (Path(tmp) / "summary.json").exists(), "a forced throttled run published"
        scratch = json.loads((Path(tmp) / "scratch-summary.json").read_text(encoding="utf-8"))
        assert "aborted" not in scratch, "a forced run must not claim it was aborted"
        assert scratch["throttling"]["total"] > 0
        assert scratch["throttling"]["continued"] is True
        assert "throttle:" in out.getvalue(), out.getvalue()

        # The guard still refuses it, and --force is still the only way in.
        try:
            aggregate([scratch])
        except ValueError as exc:
            assert "429" in str(exc), exc
        else:
            raise AssertionError("the aggregate folded a forced throttled run into a distribution")
        assert aggregate([scratch], force=True)["throttled"] == [(1, scratch["throttling"]["total"])]
    print("  [PASS] continuing past a throttle is opt-in and stays non-evidence")


def test_aggregate_drops_an_arm_or_metric_missing_from_a_run():
    """A distribution over different things is not a distribution."""
    from aggregate_runs import aggregate

    runs = [
        {"arms": {"semantic": {"recall@1": 0.6, "mrr@10": 0.7}}},
        {"arms": {"semantic": {"recall@1": 0.7}}},
        {"arms": {"semantic": {"recall@1": 0.8}, "semantic-b": {"recall@1": 0.5}}},
    ]
    agg = aggregate(runs)

    assert agg["runs"] == 3
    assert agg["arms"]["semantic"]["recall@1"]["values"] == [0.6, 0.7, 0.8]
    assert "mrr@10" not in agg["arms"]["semantic"], (
        "a metric missing from a run is not a spread"
    )
    assert "semantic-b" not in agg["arms"], (
        "an arm missing from runs must not be presented"
    )
    print("  [PASS] incomplete arms and metrics are dropped, not averaged")


if __name__ == "__main__":
    # Runner last, so every test above is defined before it is called.
    try:
        test_metrics()
        test_wiring()
        test_engram_engine_scores_are_positive_and_normalised()
        test_second_embed_endpoint_flag_reaches_the_arm()
        test_second_embed_endpoint_falls_back_to_the_environment()
        test_second_embed_model_without_base_url_is_refused()
        test_keyword_fusion_leaves_nothing_to_compare()
        test_two_embed_endpoints_do_not_share_cached_vectors()
        test_default_invocation_builds_the_same_arms_as_before()
        test_ab_comparison_reuses_the_harness_metrics_and_adds_latency()
        test_ab_section_reaches_the_report_only_when_both_arms_ran()
        test_rerank_depth_flag_reaches_both_semantic_arms()
        test_rerank_depth_experiment_never_overwrites_published_evidence()
        test_aggregate_reports_median_and_spread_across_runs()
        test_aggregate_drops_an_arm_or_metric_missing_from_a_run()
        test_rpm_is_parsed_from_flag_then_environment()
        test_one_budget_governs_every_remote_arm()
        test_token_bucket_allows_a_burst_then_paces()
        test_loopback_endpoints_are_never_paced()
        test_a_429_is_recorded_never_swallowed()
        test_throttling_reaches_the_summary_the_json_and_the_ab_table()
        test_aggregate_refuses_a_throttled_run_unless_forced()
        test_requests_are_counted_per_arm_and_capability()
        test_run_cost_is_estimated_before_it_is_spent()
        test_the_estimate_gates_a_run_that_exceeds_the_window()
        test_dry_run_prints_the_plan_and_spends_nothing()
        test_main_records_the_cost_and_publishes_only_a_clean_run()
        test_the_full_report_carries_a_per_query_record_for_every_arm_and_query()
        test_the_budget_halts_after_the_first_429()
        test_main_aborts_the_run_on_the_first_429()
        test_continue_on_throttle_is_opt_in_and_still_not_a_measurement()
        print("All bench tests passed.")
    except Exception:
        import traceback
        traceback.print_exc()
        sys.exit(1)
