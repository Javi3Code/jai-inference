"""Pre-embedding text cap: a measurable option, off unless configured.

Motivation (odd/tasks/rerank-cache-and-embed-variants.md, T2 / S4): the remaining
levers for embedding cost are a smaller model or fewer tokens per document, and
both change what a vector represents. So the cap may be *measured*, never adopted
as a default: unset, ``0`` or a negative value means "off", and off must change
nothing at all -- the same request bodies, the same cache keys.

The knob is ``NAN_EMBED_MAX_CHARS``, in characters (Unicode code points), because
a character is deterministic without owning a tokenizer: the same input and the
same limit always produce the same text on the wire.

Two properties are load-bearing and pinned below:

* the cap applies to every text that goes through ``embed()`` -- queries
  included -- and per text, never to the batch total;
* the cache is keyed by the text actually sent, so changing the limit is a miss
  rather than a stale hit. A cached vector was computed from what the endpoint
  saw, and a key computed from the caller's original text would serve it back
  for text the endpoint never saw.

Every test talks to an in-process ``http.server`` that records the raw request
body: no test here touches the network, and no test reads or writes a real cache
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

from providers import EMBED_MAX_CHARS_ENV, NaNProvider  # noqa: E402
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


class _Handler(BaseHTTPRequestHandler):
    """Records the raw body it received and answers like the real endpoint."""

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        body = json.loads(raw or b"{}")
        self.server.requests.append(
            {"path": self.path, "raw": raw, "body": body}
        )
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
                                int(hashlib.sha256(text.encode("utf-8")).hexdigest()[:8], 16)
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

    def embed_inputs(self):
        """Every ``input`` list sent to ``/embeddings``, one list per request."""
        return [
            request["body"].get("input", [])
            for request in self.requests
            if request["path"].endswith("/embeddings")
        ]

    def embed_bodies(self):
        return [
            request["body"]
            for request in self.requests
            if request["path"].endswith("/embeddings")
        ]

    def rerank_bodies(self):
        return [
            request["body"]
            for request in self.requests
            if request["path"].endswith("/rerank")
        ]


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


# --- Off: unset, blank, 0 and negative all mean "send the text" --------------


def test_off_by_default_sends_a_byte_identical_request_body(clean_nan_env):
    """Unset changes nothing: the body is exactly what it was before the knob."""
    texts = ["worktree cleanup notes", "release checklist"]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        NaNProvider().embed(list(texts))

    assert server.requests[0]["raw"] == json.dumps(
        {"model": MODEL, "input": texts}
    ).encode("utf-8")


@pytest.mark.parametrize(
    "value",
    [
        pytest.param(None, id="unset"),
        pytest.param("", id="blank"),
        pytest.param("0", id="zero"),
        pytest.param("-80", id="negative"),
        pytest.param("  ", id="whitespace"),
        pytest.param("not-a-number", id="unparsable"),
    ],
)
def test_off_values_send_the_text_untouched(clean_nan_env, value):
    """``0`` and negative mean off, not "empty text"."""
    texts = ["worktree cleanup notes", "release checklist"]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        if value is not None:
            clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, value)
        NaNProvider().embed(list(texts))

    assert server.embed_inputs() == [texts]


# --- On: exactly the prefix, per text, never more ---------------------------


def test_configured_limit_sends_exactly_the_prefix_and_never_more(clean_nan_env):
    texts = ["worktree cleanup", "notes"]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")
        NaNProvider().embed(list(texts))

    assert server.embed_inputs() == [["worktree", "notes"]]
    assert all(len(sent) <= 8 for sent in server.embed_inputs()[0])


def test_the_cap_applies_per_text_not_to_the_batch_total(clean_nan_env):
    """Three 10-character texts with a limit of 5 still yield three 5-char texts."""
    texts = ["a" * 10, "b" * 10, "c" * 10]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "5")
        NaNProvider().embed(list(texts))

    sent = server.embed_inputs()[0]
    assert len(sent) == 3, "a batch-wide budget would have sent one or none"
    assert sent == ["aaaaa", "bbbbb", "ccccc"]


def test_texts_sharing_a_prefix_stay_distinct_under_a_larger_limit(clean_nan_env):
    """The cap is a prefix cut, not a hash: the shared prefix does not merge them."""
    texts = ["alpha-1 notes", "alpha-2 notes"]
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "12")
        store = EmbeddingStore(cache_path=None)
        vectors = store.vectors(NaNProvider(), list(texts))

    sent = server.embed_inputs()[0]
    assert sent == ["alpha-1 note", "alpha-2 note"]
    assert len(set(sent)) == 2, "two distinct texts must not collapse into one"
    assert len(vectors) == 2
    assert len(set(map(tuple, vectors))) == 2, "each text got its own vector"
    assert store.stats() == {"hits": 0, "misses": 2, "size": 2}


def test_a_limit_larger_than_the_text_is_a_no_op(clean_nan_env):
    """A limit that cannot bite leaves text and cache key exactly as off."""
    text = "hola"
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        store = EmbeddingStore(cache_path=None)
        provider = NaNProvider()
        store.vectors(provider, [text])  # off
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "1000")
        store.vectors(provider, [text])  # limit bigger than the text

    assert server.embed_inputs() == [[text]]
    assert store.stats() == {"hits": 1, "misses": 1, "size": 1}


# --- The cache must not lie: keys follow the text actually sent --------------


def test_changing_the_limit_is_a_miss_not_a_stale_hit(clean_nan_env):
    """A vector belongs to the sent text, so a new limit cannot reuse the old one."""
    text = "0123456789abcdef"
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")
        store = EmbeddingStore(cache_path=None)
        provider = NaNProvider()

        store.vectors(provider, [text])
        assert server.embed_inputs() == [["01234567"]]

        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "16")
        store.vectors(provider, [text])

    assert server.embed_inputs() == [["01234567"], [text]], (
        "the wider limit must not be served the narrow limit's vector"
    )
    assert store.stats() == {"hits": 0, "misses": 2, "size": 2}

    # And the same limit twice is still a hit: the key is stable.
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")
        store = EmbeddingStore(cache_path=None)
        provider = NaNProvider()
        store.vectors(provider, [text])
        store.vectors(provider, [text])

    assert server.embed_inputs() == [["01234567"]]
    assert store.stats() == {"hits": 1, "misses": 1, "size": 1}


def test_a_capped_run_leaves_nothing_under_the_untouched_key(clean_nan_env):
    """The reverse direction: turning the cap off must re-embed, not reuse."""
    text = "0123456789abcdef"
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")
        store = EmbeddingStore(cache_path=None)
        provider = NaNProvider()
        store.vectors(provider, [text])

        clean_nan_env.delenv(EMBED_MAX_CHARS_ENV)
        store.vectors(provider, [text])

    assert server.embed_inputs() == [["01234567"], [text]]


def test_off_keeps_the_historical_cache_key(clean_nan_env):
    """PRESERVE: with the knob off, every existing cache entry still resolves."""
    text = "worktree cleanup notes"
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        provider = NaNProvider()
        store = EmbeddingStore(cache_path=None)
        store.vectors(provider, [text])

        historical = hashlib.sha256(
            f"{provider.fingerprint()}:{text}".encode("utf-8")
        ).hexdigest()
        assert historical in store._cache


def test_the_limit_is_not_part_of_the_provider_fingerprint(clean_nan_env):
    """The key is honest because it hashes the sent text, not the setting."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        provider = NaNProvider()
        off = provider.fingerprint()

        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")

        assert NaNProvider().fingerprint() == off


# --- Applies to everything that goes through embed(), queries included ------


CANDIDATES = [
    {"id": 1, "keyword_score": 3.0, "content": "worktree cleanup notes"},
    {"id": 2, "keyword_score": 1.0, "content": "release checklist"},
]
QUERY = "how does the worktree cleanup work"


def test_smart_search_caps_its_query_as_well_as_its_candidates(clean_nan_env):
    """A rule that skipped queries would be a rule nobody can reason about."""
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "10")
        retriever = SmartRetrieval(
            provider=NaNProvider(), store=EmbeddingStore(cache_path=None)
        )
        retriever.smart_search(QUERY, keyword_results=list(CANDIDATES))

    sent = [text for request in server.embed_inputs() for text in request]
    assert sent, "nothing was embedded"
    assert all(len(text) <= 10 for text in sent), sent
    assert QUERY[:10] in sent, "the query reached the embedder whole"
    assert "worktree c" in sent, "a candidate was not capped"

    # The cap governs the embedder, not the reranker: the rerank keeps the
    # content the caller actually holds, because a score must describe it.
    reranked = [doc for body in server.rerank_bodies() for doc in body["documents"]]
    assert "worktree cleanup notes" in reranked


def test_find_related_caps_its_target_and_its_corpus(clean_nan_env):
    with fake_endpoint() as server:
        _point_at_embedder(clean_nan_env, server)
        clean_nan_env.setenv(EMBED_MAX_CHARS_ENV, "8")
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

    sent = [text for request in server.embed_inputs() for text in request]
    assert all(len(text) <= 8 for text in sent), sent
    assert "worktree" in sent, "the target content was not capped"
    assert "release " in sent, "a corpus text was not capped"
