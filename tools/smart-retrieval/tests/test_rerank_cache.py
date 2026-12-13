"""Rerank score cache: the same query over the same documents pays no request.

Motivation (odd/tasks/rerank-cache-and-embed-variants.md, T1 / S1-S3): telemetry
showed find_related at a median of 7 s with one observation queried eight times,
the same query text reranked against the same candidate contents every time.
Embeddings were already cached; the rerank was not.

Every test below uses an in-process stand-in for the HTTP endpoint: no network,
and the fake scores each document from the URL, model, query and document it was
asked about, so a stale cache hit shows up as a wrong *number*, not merely as a
missing request. Every cache path is a tmp_path, so no test reads or writes the
real ~/.engram/ state directory.
"""

import hashlib
import io
import json
import os
import sys

import pytest

sys.path.append(os.path.abspath("src"))

from providers import NaNProvider
from smart_retrieval import SmartRetrieval
from stores import EmbeddingStore, RerankStore, resolve_rerank_cache_path

SECRET = "sk-rerank-secret-must-never-be-written"


class _FakeResponse(io.BytesIO):
    def __enter__(self):
        return self

    def __exit__(self, *a):
        return False


class _FakeRerankServer:
    """Counting stand-in for the rerank endpoint. Deterministic per request."""

    def __init__(self, order=None):
        self.urls = []
        self.bodies = []
        self.responses = []
        # Optional permutation of the response order, so a cache that reorders
        # entries is visible.
        self.order = order

    def __call__(self, req, timeout=None):
        body = json.loads(req.data.decode("utf-8"))
        self.urls.append(req.full_url)
        self.bodies.append(body)

        scored = []
        for i, doc in enumerate(body["documents"]):
            digest = hashlib.sha256(
                f"{req.full_url}|{body['model']}|{body['query']}|{doc}".encode("utf-8")
            ).hexdigest()
            scored.append({"index": i, "score": int(digest[:8], 16) / 0x100000000})
        if self.order is not None:
            scored = [scored[i] for i in self.order]

        self.responses.append(scored)
        return _FakeResponse(json.dumps({"results": scored}).encode("utf-8"))

    @property
    def count(self):
        return len(self.bodies)


@pytest.fixture
def server(monkeypatch):
    """A fake rerank endpoint plus the environment that points NaNProvider at it."""
    fake = _FakeRerankServer()
    monkeypatch.setattr("urllib.request.urlopen", fake)
    monkeypatch.setenv("NAN_RERANK_API_KEY", SECRET)
    monkeypatch.setenv("NAN_RERANK_BASE_URL", "https://rerank.one.example/v1")
    monkeypatch.setenv("NAN_RERANK_MODEL", "rerank-a")
    monkeypatch.setenv("NAN_TIMEOUT", "5")
    monkeypatch.delenv("NAN_RERANK_CACHE_PATH", raising=False)
    return fake


DOCS = ["the first memory", "the second memory", "the third memory"]
QUERY = "how does the cache work"


def _rerank(store, provider, query=QUERY, docs=DOCS):
    return store.scores(provider, query, docs)


# --- S2: a hit costs nothing and changes nothing ----------------------------


def test_second_identical_rerank_issues_no_request_and_returns_identical_scores(
    server, tmp_path
):
    provider = NaNProvider()
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))

    first = _rerank(store, provider)
    assert server.count == 1
    assert first == server.responses[0], "a miss returns exactly what was returned"

    second = _rerank(store, provider)

    assert server.count == 1, "a hit must not pay a request"
    assert second == first, "a hit must return the same scores in the same order"
    assert store.stats() == {"hits": 1, "misses": 1, "size": 1}


def test_scores_are_the_endpoint_floats_not_rounded_or_recomputed(server, tmp_path):
    provider = NaNProvider()
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))

    result = _rerank(store, provider)
    returned = server.responses[0]

    assert all(isinstance(item["score"], float) for item in result)
    assert [item["score"] for item in result] == [item["score"] for item in returned]


def test_a_new_process_on_the_same_file_reranks_nothing(server, tmp_path):
    """A fresh store on the same path is exactly what a new MCP process builds."""
    cache_file = str(tmp_path / "rerank.json")
    first = _rerank(RerankStore(cache_path=cache_file), NaNProvider())
    assert server.count == 1
    assert json.loads(open(cache_file, encoding="utf-8").read())

    second = _rerank(RerankStore(cache_path=cache_file), NaNProvider())

    assert server.count == 1, "a warm cache must not call the provider at all"
    assert second == first


def test_returned_scores_are_independent_of_the_cached_copy(server, tmp_path):
    """A caller mutating its result must not rewrite what the next hit serves."""
    provider = NaNProvider()
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))

    first = _rerank(store, provider)
    expected = [dict(item) for item in first]
    first[0]["score"] = -1.0

    assert _rerank(store, provider) == expected


def test_response_order_is_preserved(server, tmp_path):
    """The caller indexes into the returned list: order is part of the answer."""
    server.order = [2, 0, 1]
    provider = NaNProvider()
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))

    result = _rerank(store, provider)
    assert [item["index"] for item in result] == [2, 0, 1]
    assert result == server.responses[0]
    assert _rerank(store, provider) == server.responses[0]


# --- S2: everything that can change a score is in the key -------------------


def test_changed_query_text_is_a_miss(server, tmp_path):
    provider = NaNProvider()
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))

    first = _rerank(store, provider, query="first query")
    second = _rerank(store, provider, query="second query")

    assert server.count == 2, "a different query is a different rerank"
    assert second == server.responses[1]
    assert second != first


def test_changed_document_content_is_a_miss(server, tmp_path):
    provider = NaNProvider()
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))

    first = _rerank(store, provider, docs=["doc a", "doc b", "doc c"])
    second = _rerank(store, provider, docs=["doc a", "doc b", "doc c changed"])

    assert server.count == 2, "one changed document is a different rerank"
    assert second == server.responses[1]
    assert second != first


def test_changed_rerank_model_is_a_miss(server, tmp_path, monkeypatch):
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))
    first = _rerank(store, NaNProvider())

    monkeypatch.setenv("NAN_RERANK_MODEL", "rerank-b")
    second = _rerank(store, NaNProvider())

    assert server.count == 2, "a different model is a different rerank"
    assert server.bodies[1]["model"] == "rerank-b"
    assert second == server.responses[1]
    assert second != first


def test_changed_rerank_endpoint_is_a_miss(server, tmp_path, monkeypatch):
    store = RerankStore(cache_path=str(tmp_path / "rerank.json"))
    first = _rerank(store, NaNProvider())

    monkeypatch.setenv("NAN_RERANK_BASE_URL", "https://rerank.two.example/v1")
    second = _rerank(store, NaNProvider())

    assert server.count == 2, "a different endpoint is a different rerank"
    assert server.urls[1].startswith("https://rerank.two.example/v1")
    assert second == server.responses[1]
    assert second != first


def test_changed_rerank_model_and_endpoint_are_in_the_rerank_fingerprint(monkeypatch):
    monkeypatch.setenv("NAN_RERANK_BASE_URL", "https://rerank.one.example/v1")
    monkeypatch.setenv("NAN_RERANK_MODEL", "rerank-a")
    monkeypatch.setenv("NAN_EMBED_MODEL", "qwen3-embedding")
    base = NaNProvider()
    baseline_rerank = base.rerank_fingerprint()
    baseline_embed = base.fingerprint()

    monkeypatch.setenv("NAN_RERANK_MODEL", "rerank-b")
    assert NaNProvider().rerank_fingerprint() != baseline_rerank

    monkeypatch.setenv("NAN_RERANK_MODEL", "rerank-a")
    monkeypatch.setenv("NAN_RERANK_BASE_URL", "https://rerank.two.example/v1")
    assert NaNProvider().rerank_fingerprint() != baseline_rerank

    # The embedding identity must stay put: widening it would invalidate every
    # existing embedding cache for a change that cannot move a vector.
    assert NaNProvider().fingerprint() == baseline_embed


# --- S3: the embedding store's contract -------------------------------------


def test_cache_file_never_contains_a_credential(server, tmp_path, monkeypatch):
    monkeypatch.setenv("NAN_RERANK_API_KEY", SECRET)
    cache_file = tmp_path / "rerank.json"

    _rerank(RerankStore(cache_path=str(cache_file)), NaNProvider())
    written = cache_file.read_text(encoding="utf-8")

    assert json.loads(written), "the cache really was written"
    assert SECRET not in written
    assert "sk-" not in written
    assert "Authorization" not in written
    assert "Bearer" not in written


def test_corrupt_cache_file_is_an_empty_cache_and_the_call_succeeds(
    server, tmp_path, capsys
):
    cache_file = tmp_path / "rerank.json"
    cache_file.write_text("{not json at all", encoding="utf-8")

    store = RerankStore(cache_path=str(cache_file))
    assert store.stats()["size"] == 0

    result = _rerank(store, NaNProvider())

    assert result == server.responses[0]
    assert server.count == 1
    assert json.loads(cache_file.read_text(encoding="utf-8")), "the cache repairs itself"
    assert capsys.readouterr().out == ""


def test_wrongly_shaped_cache_file_is_an_empty_cache(server, tmp_path):
    cache_file = tmp_path / "rerank.json"
    cache_file.write_text(json.dumps({"key": ["not", "an", "entry"]}), encoding="utf-8")

    store = RerankStore(cache_path=str(cache_file))

    assert store.stats()["size"] == 0
    assert _rerank(store, NaNProvider()) == server.responses[0]


def test_cache_save_failure_never_raises(server, tmp_path):
    """A read-only or impossible target must not break retrieval."""
    blocker = tmp_path / "not-a-dir"
    blocker.write_text("x", encoding="utf-8")

    store = RerankStore(cache_path=str(blocker / "rerank.json"))
    assert _rerank(store, NaNProvider()) == server.responses[0]


def test_save_is_atomic_and_leaves_no_temporary_file(server, tmp_path):
    cache_file = tmp_path / "rerank.json"
    _rerank(RerankStore(cache_path=str(cache_file)), NaNProvider())

    assert json.loads(cache_file.read_text(encoding="utf-8"))
    assert [p.name for p in tmp_path.iterdir()] == ["rerank.json"], (
        "no temporary file may be left behind"
    )


# --- configuration mirrors the embedding cache ------------------------------


def test_cache_path_defaults_to_the_embedding_cache_directory():
    embeddings = os.path.join(
        os.path.expanduser("~"), ".engram", "smart-retrieval", "embeddings.json"
    )
    expected = os.path.join(
        os.path.expanduser("~"), ".engram", "smart-retrieval", "rerank.json"
    )
    assert resolve_rerank_cache_path(None, embedding_cache_path=embeddings) == expected
    assert resolve_rerank_cache_path("", embedding_cache_path=embeddings) == expected
    assert resolve_rerank_cache_path("   ", embedding_cache_path=embeddings) == expected


def test_cache_path_explicit_value_wins(tmp_path):
    explicit = str(tmp_path / "elsewhere" / "scores.json")
    embeddings = str(tmp_path / "embeddings.json")

    assert resolve_rerank_cache_path(explicit, embedding_cache_path=embeddings) == explicit


def test_cache_disable_tokens_mean_in_memory(tmp_path):
    embeddings = str(tmp_path / "embeddings.json")
    for value in ("-", "off", "OFF", " Off ", "OFF\n"):
        assert resolve_rerank_cache_path(value, embedding_cache_path=embeddings) is None, value


def test_in_memory_embedding_store_keeps_the_rerank_cache_in_memory():
    """The library default writes no file; only a configured cache does."""
    assert resolve_rerank_cache_path(None, embedding_cache_path=None) is None


# --- wiring: the one place the ranking rerank is called ---------------------


class _OfflineEmbedNaNProvider(NaNProvider):
    """NaNProvider whose embeddings are local; the rerank stays the real path."""

    def __init__(self):
        super().__init__()
        self.embed_calls = 0

    def embed(self, texts):
        self.embed_calls += 1
        return [[float(len(text)), 1.0] for text in texts]


def _candidates():
    return [
        {"id": 1, "title": "one", "content": "the first memory", "keyword_score": 0.9},
        {"id": 2, "title": "two", "content": "the second memory", "keyword_score": 0.8},
        {"id": 3, "title": "three", "content": "the third memory", "keyword_score": 0.7},
    ]


def test_smart_search_second_identical_call_reranks_nothing(server, tmp_path):
    retriever = SmartRetrieval(
        provider=_OfflineEmbedNaNProvider(),
        store=EmbeddingStore(cache_path=None),
        rerank_store=RerankStore(cache_path=str(tmp_path / "rerank.json")),
    )

    first = retriever.smart_search(QUERY, keyword_results=_candidates())
    assert server.count == 1
    second = retriever.smart_search(QUERY, keyword_results=_candidates())

    assert server.count == 1, "the ranking rerank must go through the cache"
    assert [r["rerank_score"] for r in second] == [r["rerank_score"] for r in first]
    assert [r["hybrid_score"] for r in second] == [r["hybrid_score"] for r in first]


def test_smart_search_places_the_cache_beside_a_configured_embedding_cache(
    server, tmp_path
):
    embeddings = tmp_path / "embeddings.json"
    retriever = SmartRetrieval(
        provider=_OfflineEmbedNaNProvider(),
        store=EmbeddingStore(cache_path=str(embeddings)),
    )

    retriever.smart_search(QUERY, keyword_results=_candidates())

    assert (tmp_path / "rerank.json").is_file(), "the default location is the same directory"
    assert embeddings.is_file()


def test_smart_search_library_default_writes_no_file(server, tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    retriever = SmartRetrieval(provider=_OfflineEmbedNaNProvider())

    retriever.smart_search(QUERY, keyword_results=_candidates())
    retriever.smart_search(QUERY, keyword_results=_candidates())

    assert retriever.rerank_store.cache_path is None
    assert list(tmp_path.iterdir()) == [], "an unconfigured retriever writes nothing"


def test_disabled_rerank_cache_writes_nothing_and_re_reranks(
    server, tmp_path, monkeypatch
):
    """`off` means no file: each fresh process pays its own request."""
    monkeypatch.setenv("NAN_RERANK_CACHE_PATH", "off")
    monkeypatch.chdir(tmp_path)

    for _ in range(2):
        retriever = SmartRetrieval(
            provider=_OfflineEmbedNaNProvider(),
            store=EmbeddingStore(cache_path=str(tmp_path / "embeddings.json")),
        )
        retriever.smart_search(QUERY, keyword_results=_candidates())
        assert retriever.rerank_store.cache_path is None

    assert server.count == 2, "a disabled cache pays every request"
    assert sorted(p.name for p in tmp_path.iterdir()) == ["embeddings.json"]


def test_explicit_rerank_cache_path_variable_wins(server, tmp_path, monkeypatch):
    elsewhere = tmp_path / "elsewhere" / "scores.json"
    monkeypatch.setenv("NAN_RERANK_CACHE_PATH", str(elsewhere))
    retriever = SmartRetrieval(
        provider=_OfflineEmbedNaNProvider(),
        store=EmbeddingStore(cache_path=str(tmp_path / "embeddings.json")),
    )

    retriever.smart_search(QUERY, keyword_results=_candidates())

    assert elsewhere.is_file()
    assert not (tmp_path / "rerank.json").exists()


# --- PRESERVE ---------------------------------------------------------------


def test_provider_rerank_itself_is_still_uncached(server):
    """Direct callers of provider.rerank() keep their current behaviour."""
    provider = NaNProvider()

    provider.rerank(QUERY, DOCS)
    provider.rerank(QUERY, DOCS)

    assert server.count == 2
