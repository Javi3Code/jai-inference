"""A task instruction on the query side of the embedding call, and nowhere else.

Motivation (odd/tasks/rerank-cache-and-embed-variants.md, T3 outcome / S5-S6):
instruction-aware embedding models expect a task instruction on the *query* side
only, and the measured comparison on this corpus picked the 8B model **with** the
instruction -- recall@1 0.620 against 0.467 without it, nDCG@5 0.805 against
0.639. The code sent the raw query, so the human's choice was not what shipped.
That is the defect this file pins shut.

Three properties are load-bearing:

* documents are never annotated. The asymmetry is the point: a document vector
  represents content, a query vector represents a task, and annotating both
  erases the distinction the instruction exists to create;
* the instruction prefixes every text of a query batch, per text -- never the
  batch, never with a cap of its own, and never cut by the truncation knob (a
  half instruction is a corrupted instruction);
* the cache keys on the text actually sent, so a query with an instruction is a
  different entry from the same text without one, two instructions are two
  entries, and a blank instruction is *off* rather than an empty prefix.
  ``fingerprint()`` does not move for any of it, exactly as the truncation cap
  does not.

Every test talks to an in-process ``http.server`` that records the raw request
body: nothing here touches the network and no test reads or writes a real cache
file (every store is in memory or under ``tmp_path``).
"""

import hashlib
import json
import os
import sys
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

sys.path.insert(
    0,
    os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "src"),
)

from providers import (  # noqa: E402
    EMBED_INSTRUCTION_ENV,
    EMBED_MAX_CHARS_ENV,
    NaNProvider,
    Provider,
)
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
    "NAN_RERANK_CACHE_PATH",
    "NAN_TIMEOUT",
    "NAN_MAX_RETRIES",
    "NAN_MAX_RETRY_WAIT",
)

MODEL = "local-embedding"

# The instruction shape the model family documents: the instruction line, then
# the query. The knob supplies the instruction, never the scaffolding around it.
INSTRUCTION = (
    "Given a web search query, retrieve relevant passages that answer the query"
)
OTHER_INSTRUCTION = "Retrieve the memory that best matches the search text"


def query_text(text: str, instruction: str = INSTRUCTION) -> str:
    return f"Instruct: {instruction}\nQuery: {text}"


class _Handler(BaseHTTPRequestHandler):
    """Records the raw body it received and answers like the real endpoint."""

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        body = json.loads(raw or b"{}")
        self.server.requests.append({"path": self.path, "raw": raw, "body": body})
        if self.path.endswith("/embeddings"):
            payload = {
                "data": [
                    {
                        "index": i,
                        # Length plus a content digest, so two texts of equal
                        # length still get distinguishable vectors.
                        "embedding": [
                            float(len(text)),
                            float(
                                int(
                                    hashlib.sha256(text.encode("utf-8")).hexdigest()[:8],
                                    16,
                                )
                                % 1000
                            ),
                            1.0,
                        ],
                    }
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


class _RecordingServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), _Handler)
        self.requests = []

    @property
    def url(self) -> str:
        host, port = self.server_address[:2]
        return f"http://{host}:{port}/v1"

    def embed_requests(self):
        return [r for r in self.requests if r["path"].endswith("/embeddings")]

    def embed_bodies(self):
        return [r["body"] for r in self.embed_requests()]

    def embed_inputs(self):
        """Every ``input`` list sent to ``/embeddings``, one list per request."""
        return [body.get("input", []) for body in self.embed_bodies()]

    def rerank_bodies(self):
        return [r["body"] for r in self.requests if r["path"].endswith("/rerank")]


@contextmanager
def fake_endpoint():
    server = _RecordingServer()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@pytest.fixture(autouse=True)
def clean_nan_env(monkeypatch):
    """The host environment must never decide what these tests send."""
    for name in NAN_VARS:
        monkeypatch.delenv(name, raising=False)
    return monkeypatch


def _point_at_embedder(monkeypatch, server):
    """Point both capabilities at the fake server, so nothing leaves the process."""
    monkeypatch.setenv("NAN_EMBED_BASE_URL", server.url)
    monkeypatch.setenv("NAN_EMBED_API_KEY", "embed-key")
    monkeypatch.setenv("NAN_EMBED_MODEL", MODEL)
    monkeypatch.setenv("NAN_RERANK_BASE_URL", server.url)
    monkeypatch.setenv("NAN_RERANK_API_KEY", "rerank-key")
    monkeypatch.setenv("NAN_TIMEOUT", "5")


# --- Default and off: the request body does not move ------------------------


def test_the_default_role_sends_the_text_unchanged(clean_nan_env):
    """No instruction, and no role given: exactly the body that shipped before."""
    texts = ["worktree cleanup notes", "release checklist"]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        NaNProvider().embed(list(texts))
        NaNProvider().embed(list(texts), role="document")

    expected = json.dumps({"model": MODEL, "input": texts}).encode("utf-8")
    assert [request["raw"] for request in server.embed_requests()] == [expected, expected]


@pytest.mark.parametrize(
    "value",
    [
        pytest.param(None, id="unset"),
        pytest.param("", id="blank"),
        pytest.param("   ", id="spaces"),
        pytest.param("\n\t ", id="whitespace"),
    ],
)
def test_a_blank_instruction_sends_the_query_untouched(clean_nan_env, value):
    """An empty prefix would be a different text for the same meaning: it is off."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        if value is not None:
            clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, value)
        NaNProvider().embed(["hola"], role="query")

    assert server.embed_requests()[0]["raw"] == json.dumps(
        {"model": MODEL, "input": ["hola"]}
    ).encode("utf-8")


def test_a_whitespace_instruction_keeps_the_cache_entry_hot(clean_nan_env):
    """Off means one entry, not two keys that hold the same vector."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        store = EmbeddingStore(cache_path=None)
        provider = NaNProvider()
        store.vectors(provider, ["hola"], role="query")
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, "   ")
        store.vectors(provider, ["hola"], role="query")

    assert server.embed_inputs() == [["hola"]]
    assert store.stats() == {"hits": 1, "misses": 1, "size": 1}


# --- Configured: queries only, per text, never a document -------------------


def test_a_configured_instruction_prefixes_queries_only(clean_nan_env):
    """The asymmetry is the point, so both sides are pinned byte for byte."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        provider = NaNProvider()
        provider.embed(["hola"], role="query")
        provider.embed(["hola"], role="document")
        provider.embed(["hola"])  # the default is a document

    assert server.embed_inputs()[0] == [query_text("hola")]
    document_body = json.dumps({"model": MODEL, "input": ["hola"]}).encode("utf-8")
    assert [request["raw"] for request in server.embed_requests()[1:]] == [
        document_body,
        document_body,
    ]


def test_the_instruction_is_applied_to_every_text_of_a_query_batch(clean_nan_env):
    """Per text: a batch of three queries is three instructed queries."""
    texts = ["hola", "mundo", "adios"]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        NaNProvider().embed(list(texts), role="query")

    assert server.embed_inputs() == [[query_text(text) for text in texts]]


def test_the_truncation_cap_bounds_the_text_not_the_instruction(clean_nan_env):
    """A cut instruction is a corrupted instruction, so the cap applies first."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")
        NaNProvider().embed(["worktree cleanup notes"], role="query")

    assert server.embed_inputs() == [[query_text("worktree")]]


def test_an_unknown_role_is_refused_rather_than_read_as_a_document(clean_nan_env):
    """A typo must not silently drop the instruction the human chose."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        with pytest.raises(ValueError):
            NaNProvider().embed(["hola"], role="querry")

    assert server.requests == [], "nothing may be sent for a role that does not exist"


# --- The cache follows the text actually sent ------------------------------


def test_a_query_with_an_instruction_is_a_different_cache_entry(clean_nan_env):
    """A vector belongs to the sent text, so the instruction cannot be a stale hit."""
    text = "how does the worktree cleanup work"
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        store = EmbeddingStore(cache_path=None)
        provider = NaNProvider()
        fingerprint = provider.fingerprint()

        store.vectors(provider, [text], role="query")  # instruction off
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        store.vectors(provider, [text], role="query")
        store.vectors(provider, [text], role="query")  # same instruction: a hit

    assert server.embed_inputs() == [[text], [query_text(text)]]
    assert store.stats() == {"hits": 1, "misses": 2, "size": 2}
    assert set(store._cache) == {
        hashlib.sha256(f"{fingerprint}:{text}".encode("utf-8")).hexdigest(),
        hashlib.sha256(f"{fingerprint}:{query_text(text)}".encode("utf-8")).hexdigest(),
    }
    # The instruction reaches the cache through the hashed text, never through
    # the provider's identity: a config knob must not invalidate other vectors.
    assert NaNProvider().fingerprint() == fingerprint


def test_two_instructions_are_two_entries(clean_nan_env):
    """Changing the instruction changes the question, so it changes the key."""
    text = "how does the worktree cleanup work"
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        provider = NaNProvider()
        store = EmbeddingStore(cache_path=None)

        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        store.vectors(provider, [text], role="query")
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, OTHER_INSTRUCTION)
        store.vectors(provider, [text], role="query")

    assert server.embed_inputs() == [
        [query_text(text, INSTRUCTION)],
        [query_text(text, OTHER_INSTRUCTION)],
    ]
    assert store.stats() == {"hits": 0, "misses": 2, "size": 2}


def test_a_provider_with_the_historical_signature_keeps_working(clean_nan_env):
    """A third-party provider that never heard of roles is not broken by them.

    The role keyword is passed only to a provider that declares it, and the text
    reaches the provider unprepared so its own preprocessing runs exactly once --
    a prefix applied twice is a different text from the one the cache keyed.
    """

    class LegacyProvider(Provider):
        def __init__(self):
            self.sent = []

        def embed(self, texts):  # the historical signature: no role
            self.sent.append([self.embed_input(text) for text in texts])
            return [[float(len(self.embed_input(text)))] for text in texts]

        def embed_input(self, text):
            return f"[{text}]"

        def rerank(self, query, docs):
            return []

        def is_available(self):
            return True

        def name(self):
            return "legacy"

    provider = LegacyProvider()
    store = EmbeddingStore(cache_path=None)
    vectors = store.vectors(provider, ["hola"], role="query")

    assert provider.sent == [["[hola]"]], "the provider prepared its text once"
    assert vectors == [[6.0]]
    assert store.stats() == {"hits": 0, "misses": 1, "size": 1}
    assert set(store._cache) == {
        hashlib.sha256(f"{provider.fingerprint()}:[hola]".encode("utf-8")).hexdigest()
    }, "the key is the text the provider said it sends"


# --- The two entry points state their role ---------------------------------


CANDIDATES = [
    {"id": 1, "keyword_score": 3.0, "content": "worktree cleanup notes"},
    {"id": 2, "keyword_score": 1.0, "content": "release checklist"},
]
QUERY = "how does the worktree cleanup work"


def test_smart_search_instructs_its_query_and_leaves_its_documents_alone(
    clean_nan_env,
):
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        retriever = SmartRetrieval(
            provider=NaNProvider(), store=EmbeddingStore(cache_path=None)
        )
        retriever.smart_search(QUERY, keyword_results=[dict(c) for c in CANDIDATES])

    assert server.embed_inputs() == [
        [query_text(QUERY)],
        [candidate["content"] for candidate in CANDIDATES],
    ]
    # The rerank is a different endpoint and receives the content the caller
    # holds: an instruction belongs to the embedder, not to every request.
    reranked = [
        document for body in server.rerank_bodies() for document in body["documents"]
    ]
    assert reranked, "nothing was reranked"
    assert all(INSTRUCTION not in document for document in reranked)


def test_find_related_instructs_its_target_content_and_its_corpus_stays_documents(
    clean_nan_env,
):
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_INSTRUCTION_ENV, INSTRUCTION)
        retriever = SmartRetrieval(
            provider=NaNProvider(), store=EmbeddingStore(cache_path=None)
        )
        retriever.find_related(
            1,
            content="worktree cleanup notes",
            corpus=[
                {"id": 1, "content": "worktree cleanup notes"},
                {"id": 2, "content": "release checklist"},
            ],
        )

    assert server.embed_inputs() == [
        [query_text("worktree cleanup notes")],
        ["worktree cleanup notes", "release checklist"],
    ]
