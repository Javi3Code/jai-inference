"""Each retrieval capability must be independently addressable.

S2: embeddings and rerank each resolve their own base URL, credential and model,
so embeddings can run on a local OpenAI-compatible server while rerank stays on
NaN — and either can move again by configuration alone. S3: with only
``NAN_BASE_URL`` + ``NAN_API_KEY`` set, both land on that one endpoint with that
one key, exactly as before. S4: the vector-cache identity follows the embed
endpoint, never the rerank one, because rerank produces no vectors. S5: an
unreachable or misconfigured embed endpoint still degrades to keyword with a
recorded reason and nothing raises.

Two local ``http.server`` instances stand in for the two endpoints, so no test
in this file touches the network. The last four tests answer with the embedding
payload actually measured on a real local OpenAI-compatible server (S6), so the
local-embedding path is checked against reality instead of a fixture we invented.
"""

import hashlib
import json
import os
import re
import socket
import sys
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

sys.path.insert(
    0,
    os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src"),
)

from providers import KeywordProvider, NaNProvider  # noqa: E402
from smart_retrieval import SmartRetrieval  # noqa: E402
from stores import EmbeddingStore  # noqa: E402

NAN_VARS = (
    "NAN_API_KEY",
    "NAN_BASE_URL",
    "NAN_EMBED_API_KEY",
    "NAN_EMBED_BASE_URL",
    "NAN_EMBED_MODEL",
    "NAN_EMBED_MAX_CHARS",
    "NAN_EMBED_INSTRUCTION",
    "NAN_RERANK_API_KEY",
    "NAN_RERANK_BASE_URL",
    "NAN_RERANK_MODEL",
    "NAN_TIMEOUT",
    "NAN_MAX_RETRIES",
    "NAN_MAX_RETRY_WAIT",
)

CANDIDATES = [
    {"id": 1, "keyword_score": 3.0, "content": "worktree cleanup notes"},
    {"id": 2, "keyword_score": 1.0, "content": "release checklist"},
]

# Observed live on a real local OpenAI-compatible embedding server: one row per
# input, each row naming its own ``index`` and holding 4096 floats, wrapped in an
# ``object``/``model``/``usage`` envelope the client does not need. The previous
# fixture here was a two-float vector, which proved the plumbing and nothing
# about the dimension the local path actually produces.
OBSERVED_DIMENSIONS = 4096


def observed_vector(text, dimensions=OBSERVED_DIMENSIONS):
    """A 4096-dim vector for *text*: deterministic, topical, no invented geometry.

    Tokens are hashed into the dimensions, so two texts that share a word have a
    positive cosine and two that share nothing are orthogonal -- the properties a
    real embedding server has. It also makes a row identifiable, which is what
    lets the ordering assertions tell one row from another.
    """
    vector = [0.0] * dimensions
    for token in re.findall(r"\w+", text.lower()):
        position = int(hashlib.sha256(token.encode("utf-8")).hexdigest()[:8], 16)
        vector[position % dimensions] += 1.0
    if not any(vector):
        vector[0] = 1.0
    return vector


class _Handler(BaseHTTPRequestHandler):
    """Records what it received and answers like an OpenAI-compatible server."""

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        body = json.loads(raw or b"{}")
        self.server.requests.append(
            {
                "path": self.path,
                "authorization": self.headers.get("Authorization"),
                "body": body,
            }
        )
        if self.path.endswith("/embeddings"):
            payload = {
                "data": [
                    {"index": i, "embedding": [float(len(text)), 1.0]}
                    for i, text in enumerate(body.get("input", []))
                ]
            }
        elif self.path.endswith("/rerank"):
            payload = {
                "results": [
                    {"index": i, "relevance_score": 1.0 / (i + 1)}
                    for i in range(len(body.get("documents", [])))
                ]
            }
        else:
            payload = {}
        data = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):  # never write test noise to stderr
        pass


class _ObservedEmbeddingHandler(BaseHTTPRequestHandler):
    """Answers ``/v1/embeddings`` with the payload a real local server returned.

    Verbatim in structure, not in floats: ``object``/``model``/``data``/``usage``
    and one ``object``/``index``/``embedding`` row of 4096 floats per input. The
    rows are derived from the input text so a test can tell which is which, and
    they can be sent out of order on purpose, because a server is allowed to.
    """

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        body = json.loads(raw or b"{}")
        rows = [
            {"object": "embedding", "index": i, "embedding": observed_vector(text)}
            for i, text in enumerate(body.get("input", []))
        ]
        if self.server.row_order:
            rows = [rows[i] for i in self.server.row_order]
        payload = {"data": rows}
        if self.server.include_envelope:
            payload = {
                "object": "list",
                "model": body.get("model", "local-embedding"),
                "data": rows,
                "usage": {"prompt_tokens": 9, "total_tokens": 9},
            }
        self.server.requests.append(
            {
                "path": self.path,
                "authorization": self.headers.get("Authorization"),
                "body": body,
                "sent_indexes": [row["index"] for row in rows],
                "response_keys": sorted(payload),
            }
        )
        data = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *args):  # never write test noise to stderr
        pass


class _RecordingServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, handler=_Handler):
        super().__init__(("127.0.0.1", 0), handler)
        self.requests = []

    @property
    def url(self) -> str:
        host, port = self.server_address[:2]
        return f"http://{host}:{port}/v1"


class _ObservedEmbeddingServer(_RecordingServer):
    """The recording server, with the two knobs the observed payload needs."""

    def __init__(self, row_order=None, include_envelope=True):
        super().__init__(_ObservedEmbeddingHandler)
        self.row_order = row_order
        self.include_envelope = include_envelope


@contextmanager
def fake_endpoint(server_class=_RecordingServer, **server_kwargs):
    server = server_class(**server_kwargs)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@contextmanager
def dead_endpoint():
    """A port bound but not listening: connections are refused, nothing listens."""
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    try:
        yield f"http://127.0.0.1:{port}/v1"
    finally:
        sock.close()


@pytest.fixture(autouse=True)
def clean_nan_env(monkeypatch):
    """The host environment must never decide what these tests resolve."""
    for name in NAN_VARS:
        monkeypatch.delenv(name, raising=False)
    return monkeypatch


def test_embed_and_rerank_reach_their_own_endpoints(clean_nan_env):
    """S2: one provider instance, two independently addressed capabilities."""
    with fake_endpoint() as embed_server, fake_endpoint() as rerank_server:
        clean_nan_env.setenv("NAN_BASE_URL", "http://127.0.0.1:1/v1")  # must be unused
        clean_nan_env.setenv("NAN_EMBED_BASE_URL", embed_server.url)
        clean_nan_env.setenv("NAN_RERANK_BASE_URL", rerank_server.url)
        clean_nan_env.setenv("NAN_EMBED_API_KEY", "embed-key")
        clean_nan_env.setenv("NAN_RERANK_API_KEY", "rerank-key")

        provider = NaNProvider()
        assert provider.embed(["hola", "mundo"]) == [[4.0, 1.0], [5.0, 1.0]]
        assert [item["index"] for item in provider.rerank("hola", ["a", "b"])] == [0, 1]

    assert [r["path"] for r in embed_server.requests] == ["/v1/embeddings"]
    assert [r["path"] for r in rerank_server.requests] == ["/v1/rerank"]
    embed_body = embed_server.requests[0]["body"]
    rerank_body = rerank_server.requests[0]["body"]
    assert embed_body["input"] == ["hola", "mundo"]
    assert embed_body["model"] == "qwen3-embedding"
    assert rerank_body["documents"] == ["a", "b"]
    assert rerank_body["model"] == "rerank"


def test_each_capability_sends_its_own_credential(clean_nan_env):
    """S2: a split endpoint usually means a split credential."""
    with fake_endpoint() as embed_server, fake_endpoint() as rerank_server:
        clean_nan_env.setenv("NAN_BASE_URL", "http://127.0.0.1:1/v1")
        clean_nan_env.setenv("NAN_API_KEY", "shared-key")
        clean_nan_env.setenv("NAN_EMBED_BASE_URL", embed_server.url)
        clean_nan_env.setenv("NAN_RERANK_BASE_URL", rerank_server.url)
        clean_nan_env.setenv("NAN_EMBED_API_KEY", "embed-key")
        clean_nan_env.setenv("NAN_RERANK_API_KEY", "rerank-key")

        provider = NaNProvider()
        provider.embed(["hola"])
        provider.rerank("hola", ["a"])

    assert [r["authorization"] for r in embed_server.requests] == ["Bearer embed-key"]
    assert [r["authorization"] for r in rerank_server.requests] == ["Bearer rerank-key"]


def test_each_capability_uses_its_own_model(clean_nan_env):
    """S2: the model id is resolved per capability, not shared."""
    with fake_endpoint() as embed_server, fake_endpoint() as rerank_server:
        clean_nan_env.setenv("NAN_EMBED_BASE_URL", embed_server.url)
        clean_nan_env.setenv("NAN_RERANK_BASE_URL", rerank_server.url)
        clean_nan_env.setenv("NAN_EMBED_API_KEY", "embed-key")
        clean_nan_env.setenv("NAN_RERANK_API_KEY", "rerank-key")
        clean_nan_env.setenv("NAN_EMBED_MODEL", "local-embedding")
        clean_nan_env.setenv("NAN_RERANK_MODEL", "nan-reranker")

        provider = NaNProvider()
        provider.embed(["hola"])
        provider.rerank("hola", ["a"])

    assert embed_server.requests[0]["body"]["model"] == "local-embedding"
    assert rerank_server.requests[0]["body"]["model"] == "nan-reranker"


def test_only_shared_url_and_key_set_serves_both_capabilities(clean_nan_env):
    """S3: the historical configuration keeps behaving byte-identically."""
    with fake_endpoint() as server:
        clean_nan_env.setenv("NAN_BASE_URL", server.url)
        clean_nan_env.setenv("NAN_API_KEY", "sk-shared")

        provider = NaNProvider()
        assert provider.name() == "nan"
        assert provider.is_available() is True
        assert provider.embed(["hola"]) == [[4.0, 1.0]]
        assert [item["index"] for item in provider.rerank("hola", ["a"])] == [0]

    assert [r["path"] for r in server.requests] == ["/v1/embeddings", "/v1/rerank"]
    assert {r["authorization"] for r in server.requests} == {"Bearer sk-shared"}


def test_defaults_stay_nan_remote(clean_nan_env):
    """S3: unset knobs still mean NaN's remote endpoint and the same two models."""
    clean_nan_env.setenv("NAN_API_KEY", "sk-test")

    provider = NaNProvider()

    assert provider.embed_base_url == "https://api.nan.builders/v1"
    assert provider.rerank_base_url == "https://api.nan.builders/v1"
    assert provider.embed_model == "qwen3-embedding"
    assert provider.rerank_model == "rerank"
    # The vector-cache key for the default configuration is unchanged.
    assert (
        provider.fingerprint()
        == "nan:qwen3-embedding:https://api.nan.builders/v1"
    )


def test_vector_identity_follows_the_embed_endpoint_only(clean_nan_env):
    """S4: rerank produces no vectors, so moving it must not move the key."""
    clean_nan_env.setenv("NAN_API_KEY", "sk-test")
    clean_nan_env.setenv("NAN_EMBED_BASE_URL", "http://127.0.0.1:8000/v1")
    clean_nan_env.setenv("NAN_RERANK_BASE_URL", "https://api.nan.builders/v1")
    base = NaNProvider().fingerprint()

    clean_nan_env.setenv("NAN_RERANK_BASE_URL", "http://127.0.0.1:9999/v1")
    assert NaNProvider().fingerprint() == base, "a rerank move invalidated the vectors"

    clean_nan_env.setenv("NAN_EMBED_BASE_URL", "http://127.0.0.1:8001/v1")
    moved_embed = NaNProvider().fingerprint()
    assert moved_embed != base, "the embed endpoint is not part of the key"

    clean_nan_env.setenv("NAN_EMBED_MODEL", "another-embedding-model")
    assert NaNProvider().fingerprint() != moved_embed, "the embed model is not part of the key"


def test_moving_rerank_does_not_re_embed_and_moving_embed_does(clean_nan_env):
    """S4 through the store: only the producing endpoint starts fresh entries."""
    with fake_endpoint() as first_embed, fake_endpoint() as second_embed:
        clean_nan_env.setenv("NAN_EMBED_API_KEY", "embed-key")
        clean_nan_env.setenv("NAN_EMBED_BASE_URL", first_embed.url)
        clean_nan_env.setenv("NAN_RERANK_BASE_URL", "https://api.nan.builders/v1")
        store = EmbeddingStore(cache_path=None)

        assert store.vectors(NaNProvider(), ["hola"]) == [[4.0, 1.0]]

        clean_nan_env.setenv("NAN_RERANK_BASE_URL", "http://127.0.0.1:9999/v1")
        store.vectors(NaNProvider(), ["hola"])
        assert len(first_embed.requests) == 1, "a rerank move must not re-embed"

        clean_nan_env.setenv("NAN_EMBED_BASE_URL", second_embed.url)
        store.vectors(NaNProvider(), ["hola"])

    assert len(second_embed.requests) == 1, "the embed endpoint is not part of the key"


def test_missing_embed_credential_degrades_to_keyword_with_reason(clean_nan_env):
    """S5: no embed credential is a real degradation, and it says so."""
    retriever = SmartRetrieval(store=EmbeddingStore(cache_path=None))

    assert isinstance(retriever.provider, KeywordProvider)
    assert retriever._auto_fallback_reason == "no_semantic_provider"

    results = retriever.smart_search("worktree", keyword_results=list(CANDIDATES))

    assert len(results) == 2
    assert {r["provider"] for r in results} == {"keyword"}
    assert {r["degraded_reason"] for r in results} == {"no_semantic_provider"}


def test_rerank_credential_alone_cannot_embed_so_it_degrades(clean_nan_env):
    """S5: a rerank-only configuration must not be selected as semantic.

    Both entry points embed first, so a provider that cannot embed is not a
    semantic provider; selecting one would hide the failure in every call.
    """
    clean_nan_env.setenv("NAN_RERANK_API_KEY", "rerank-key")

    retriever = SmartRetrieval(store=EmbeddingStore(cache_path=None))

    assert isinstance(retriever.provider, KeywordProvider)
    assert retriever._auto_fallback_reason == "no_semantic_provider"


def test_unreachable_embed_endpoint_degrades_without_raising(clean_nan_env):
    """S5: a dead embed endpoint costs the semantic arm, never the call."""
    with dead_endpoint() as embed_url:
        clean_nan_env.setenv("NAN_API_KEY", "sk-test")
        clean_nan_env.setenv("NAN_EMBED_BASE_URL", embed_url)
        clean_nan_env.setenv("NAN_TIMEOUT", "2")

        retriever = SmartRetrieval(
            provider=NaNProvider(), store=EmbeddingStore(cache_path=None)
        )
        results = retriever.smart_search("worktree", keyword_results=list(CANDIDATES))

    assert len(results) == 2, "the caller still gets its candidates back"
    for result in results:
        assert result["tier"] == "keyword"
        assert result["semantic_score"] == 0.0
        assert result["rerank_score"] == 0.0
        assert isinstance(result["degraded_reason"], str)
        assert result["degraded_reason"], "a degradation must carry a reason"
    assert retriever.stats()["degraded_count"] == 1


def _local_embedding_env(monkeypatch, base_url, model="local-embedding"):
    """Point the embed capability at *base_url*, the way a local move would."""
    monkeypatch.setenv("NAN_EMBED_BASE_URL", base_url)
    monkeypatch.setenv("NAN_EMBED_API_KEY", "local-key")
    monkeypatch.setenv("NAN_EMBED_MODEL", model)


def test_observed_local_embedding_payload_parses_into_two_4096_dim_rows(
    clean_nan_env,
):
    """S6/S2: the response measured on a real local server, not an invented one."""
    with fake_endpoint(_ObservedEmbeddingServer) as server:
        _local_embedding_env(clean_nan_env, server.url)

        vectors = NaNProvider().embed(["hola", "mundo"])

    # The fake answered the recorded shape, envelope included: an assertion that
    # would fail if this stub ever stopped resembling the observed server.
    assert server.requests[0]["response_keys"] == ["data", "model", "object", "usage"]
    assert server.requests[0]["sent_indexes"] == [0, 1]
    assert server.requests[0]["body"] == {
        "model": "local-embedding",
        "input": ["hola", "mundo"],
    }

    assert len(vectors) == 2, "one row per input text"
    assert [len(vector) for vector in vectors] == [OBSERVED_DIMENSIONS] * 2
    assert vectors == [observed_vector("hola"), observed_vector("mundo")]


def test_embedding_rows_shuffled_on_the_wire_still_follow_their_index(clean_nan_env):
    """S6: a server may return rows out of order; ``index`` decides the pairing.

    Appending positionally would pair every document with another document's
    vector, which is a wrong answer rather than a parse error, so it is pinned.
    """
    with fake_endpoint(_ObservedEmbeddingServer, row_order=[1, 0]) as server:
        _local_embedding_env(clean_nan_env, server.url)

        vectors = NaNProvider().embed(["hola", "mundo"])

    assert server.requests[0]["sent_indexes"] == [1, 0], "the server was not shuffled"
    assert vectors == [observed_vector("hola"), observed_vector("mundo")]


def test_envelope_metadata_is_neither_required_nor_disturbing(clean_nan_env):
    """S6: ``object``/``model``/``usage`` ride along; ``data`` alone is enough."""
    with fake_endpoint(_ObservedEmbeddingServer) as with_envelope, fake_endpoint(
        _ObservedEmbeddingServer, include_envelope=False
    ) as without_envelope:
        _local_embedding_env(clean_nan_env, with_envelope.url)
        enriched = NaNProvider().embed(["hola", "mundo"])
        _local_embedding_env(clean_nan_env, without_envelope.url)
        bare = NaNProvider().embed(["hola", "mundo"])

    assert with_envelope.requests[0]["response_keys"] == [
        "data",
        "model",
        "object",
        "usage",
    ]
    assert without_envelope.requests[0]["response_keys"] == ["data"]
    assert enriched == bare == [observed_vector("hola"), observed_vector("mundo")]


def test_4096_dim_vectors_reach_the_similarity_path_intact(clean_nan_env):
    """S6: the measured dimension must survive into ranking, not just parsing.

    Cosine returns 0.0 on any length mismatch, so a truncated or padded vector
    would silently zero the semantic arm while every parse assertion still
    passed. A non-zero score for the candidate that shares a term with the query
    is what proves the 4096 dims arrived whole.
    """
    with fake_endpoint(
        _ObservedEmbeddingServer
    ) as embed_server, fake_endpoint() as rerank_server:
        _local_embedding_env(clean_nan_env, embed_server.url)
        clean_nan_env.setenv("NAN_RERANK_BASE_URL", rerank_server.url)
        clean_nan_env.setenv("NAN_RERANK_API_KEY", "rerank-key")

        retriever = SmartRetrieval(
            provider=NaNProvider(), store=EmbeddingStore(cache_path=None)
        )
        results = retriever.smart_search("worktree", keyword_results=list(CANDIDATES))
        # Same fingerprint, so this is served from the cache the search filled.
        embedded = retriever.store.vectors(NaNProvider(), ["worktree"])

    assert [len(vector) for vector in embedded] == [OBSERVED_DIMENSIONS]
    assert retriever.stats()["degraded_count"] == 0
    assert all("degraded_reason" not in result for result in results)

    semantic = {result["id"]: result["semantic_score"] for result in results}
    assert semantic[1] > 0.0, "the candidate sharing a term must score above zero"
    assert semantic[2] == 0.0, "a candidate sharing no term stays orthogonal"
