"""
Provider abstraction for embedding and reranking.
"""

import os
import json
import time
import urllib.request
import urllib.error
from abc import ABC, abstractmethod
from typing import Any, Dict, List, Optional


# The pre-embedding text cap: a measurement knob, off unless set.
#
# The remaining levers for embedding cost are a smaller model or fewer tokens
# per document, and both change what a vector represents -- so neither may be
# adopted on intuition (odd/tasks/rerank-cache-and-embed-variants.md, S4/S6).
# This knob exists so the second one can be *measured* on the same queries with
# the reranker held constant, and stays off unless someone asks for it.
#
# It is expressed in characters (Unicode code points) because a character is a
# unit a human can reason about and a cut that needs no tokenizer: the same text
# and the same limit always send the same bytes, on every machine, and the cut
# never lands inside a code point. "Tokens" would mean trusting whichever
# tokenizer this layer does not own.
#
# Unset, blank, unparsable, ``0`` and negative all mean *off*, never "empty".
EMBED_MAX_CHARS_ENV = "NAN_EMBED_MAX_CHARS"


def resolve_embed_max_chars(value: Optional[str]) -> int:
    """Parse the cap: characters per text, or ``0`` for off.

    Only a positive integer turns the cap on. Everything else -- unset, blank,
    a negative number, or text that is not an integer -- is off, because a knob
    typed at a shell prompt must never silently send empty strings instead of
    the caller's text.
    """
    raw = (value or "").strip()
    if not raw:
        return 0
    try:
        limit = int(raw)
    except (TypeError, ValueError):
        return 0
    return limit if limit > 0 else 0


def truncate_for_embedding(text: str, limit: int) -> str:
    """The text actually sent for *text*: a deterministic prefix, or all of it.

    A prefix, in characters, from the start: no summarisation, no tokenizer, no
    ellipsis, and nothing that depends on the text's content. A limit of ``0``
    or less, or one longer than the text, returns *text* untouched -- which is
    what keeps an unconfigured run byte-identical to the run before this knob
    existed.
    """
    if limit <= 0 or len(text) <= limit:
        return text
    return text[:limit]


# The query-side task instruction, in the ``NAN_EMBED_*`` family.
#
# Instruction-aware embedding models expect a task instruction on the **query**
# side only. Measured on this corpus -- pure cosine ranking, the same 70
# documents and 75 queries -- the 8B model scores recall@1 0.620, recall@5 0.893
# and nDCG@5 0.805 with the instruction against 0.467 / 0.733 / 0.639 without it,
# and the human chose the instructed arm. The code sent the raw query, so what
# shipped was not what was chosen; this knob is the defect closed
# (odd/tasks/rerank-cache-and-embed-variants.md, T3 outcome, S5-S6).
#
# It carries the *instruction*, never the scaffolding around it: the ``Instruct:``
# and ``Query:`` lines are the format the model family documents and are not a
# matter of taste. Unset or blank means off, so every existing caller, every
# existing request body and every existing cache key is unchanged.
EMBED_INSTRUCTION_ENV = "NAN_EMBED_INSTRUCTION"

EMBED_QUERY_INSTRUCTION_FORMAT = "Instruct: {instruction}\nQuery: {text}"

# A role says what a text is *for*: a query carries a task, a document carries
# content. Nothing else is a role. Reading a typo as a document would silently
# drop the instruction the human chose, which is exactly the failure being fixed.
EMBED_ROLES = ("query", "document")


def resolve_embed_instruction(value: Optional[str]) -> str:
    """Parse the instruction: the text to prefix the queries with, or ``""``.

    Blank and whitespace-only are off, not "an empty prefix": an empty prefix is
    a different text for the same meaning, which would cost a re-embedding for
    nothing. Nothing else is normalised -- an instruction is free text and its
    own whitespace, punctuation and language are the caller's business.
    """
    return (value or "").strip()


def apply_embed_instruction(text: str, instruction: str) -> str:
    """The text sent for a query: the instruction line, then the query.

    An empty *instruction* returns *text* untouched, which is what keeps an
    unconfigured run -- and every request body and cache key it writes --
    byte-identical to the run before this knob existed.
    """
    if not instruction:
        return text
    return EMBED_QUERY_INSTRUCTION_FORMAT.format(instruction=instruction, text=text)


class Provider(ABC):
    """Base class — all providers implement these methods."""

    @abstractmethod
    def embed(
        self, texts: List[str], *, role: str = "document"
    ) -> List[List[float]]:
        """Embed multiple texts. Returns list of vectors.

        *role* states what the texts are for: ``"query"`` is a task to search
        with, ``"document"`` is content to be found. It defaults to
        ``"document"`` so every existing caller sends exactly what it always
        sent, and it is the only thing that decides whether the query-side
        instruction (``NAN_EMBED_INSTRUCTION``) is applied.
        """
        pass

    @abstractmethod
    def rerank(self, query: str, docs: List[str]) -> List[Dict[str, Any]]:
        """Rerank docs for query. Returns list of dicts with index and score."""
        pass

    @abstractmethod
    def is_available(self) -> bool:
        """Can this provider operate right now?"""
        pass

    @abstractmethod
    def name(self) -> str:
        """Human-readable provider name."""
        pass

    @property
    def embed_text_limit(self) -> int:
        """How many characters of each text may reach the embedder; 0 is off.

        Resolved from ``NAN_EMBED_MAX_CHARS`` on every call rather than once in
        ``__init__``, so the cap and the cache key derived from it can never
        disagree: a measurement run may change the limit between calls, and
        every key then reflects the text that call really sent.

        Deliberately not part of ``fingerprint()``: the cache is keyed by the
        sent text, so an unchanged text must keep its unchanged key, and the
        limit is already expressed there whenever it bites.
        """
        return resolve_embed_max_chars(os.environ.get(EMBED_MAX_CHARS_ENV))

    @property
    def embed_instruction(self) -> str:
        """The query-side instruction; ``""`` means off.

        Resolved from ``NAN_EMBED_INSTRUCTION`` on every call, for the same
        reason the cap is: the cache key is derived from the text actually sent,
        so a setting read once could disagree with what a later call sends.

        Deliberately not part of ``fingerprint()``: the instruction reaches the
        cache through the hashed text (a query with an instruction is a different
        text), so it must not invalidate the vectors of documents, which never
        carry one.
        """
        return resolve_embed_instruction(os.environ.get(EMBED_INSTRUCTION_ENV))

    def embed_input(self, text: str, *, role: str = "document") -> str:
        """The exact text this provider will send for *text* in *role*.

        ``embed()`` applies this to every input, and a content-addressed cache
        must key on the result rather than on the caller's original text: a
        cached vector was computed from what the endpoint saw, so keying on
        anything else serves a vector for text the endpoint never received.
        Providers that preprocess text must override this in step with
        ``embed()``.

        Two knobs meet here, in this order, and the order is load-bearing: the
        truncation cap bounds the caller's text first, then a ``query`` gets the
        instruction in front of it. Capping afterwards would send the first
        characters of the instruction and drop the query -- a corrupted
        instruction that still looks like configuration. A ``document`` never
        gets the instruction, at any length.
        """
        if role not in EMBED_ROLES:
            raise ValueError(
                f"unknown embed role {role!r}; expected one of {', '.join(EMBED_ROLES)}"
            )
        prepared = truncate_for_embedding(text, self.embed_text_limit)
        if role == "query":
            return apply_embed_instruction(prepared, self.embed_instruction)
        return prepared

    def fingerprint(self) -> str:
        """Identity of the embedding function, for content-addressed caching.

        ``name()`` is a class-level label: two NaN requests to different models
        still say "nan". A cache keyed by that serves one model's vectors for
        another, which is a wrong answer, not a slow one. Providers whose vector
        space depends on configuration (model id, endpoint) must override this
        to include everything that changes the vectors. The default preserves
        the historical ``name()`` key for providers that have no such knobs.
        """
        return self.name()

    def rerank_fingerprint(self) -> str:
        """Identity of the rerank function, for content-addressed score caching.

        Kept separate from ``fingerprint()`` on purpose. The two capabilities
        resolve their endpoint, credential and model independently, so a rerank
        knob must not invalidate a cache of embeddings (which no rerank setting
        can move) and an embedding knob must not invalidate a cache of scores.
        Providers whose scores depend on configuration must override this to
        include everything that changes them; the default preserves a
        ``name()`` key for providers that have no such knobs.
        """
        return self.name()


class NaNProvider(Provider):
    """
    Default: NaN.builders embeddings + reranking (GRATIS, unlimited).
    Uses qwen3-embedding (4096 dims) and rerank (Qwen3-Reranker-8B).

    Base URL, credential and model are resolved **per capability**, so one
    instance can embed against a local OpenAI-compatible server while it
    reranks on NaN, and either half can be moved again by configuration alone.
    Resolution is first-match-wins per capability; ``NAN_BASE_URL`` and
    ``NAN_API_KEY`` stay the shared fallback, so an environment that sets only
    those two behaves exactly as it always has.

    ``NAN_EMBED_MAX_CHARS`` optionally caps how many characters of each text
    reach the embedder (see the module docstring and ``embed_input``). It is a
    measurement knob, off by default, and it applies to every text embedded --
    queries included -- never to the rerank texts and never to the batch total.

    ``NAN_EMBED_INSTRUCTION`` optionally prefixes the instruction-aware model's
    task instruction to the texts embedded as ``role="query"``. Documents never
    receive it: the asymmetry is the point, because a document vector represents
    content and a query vector represents a task. Neither the instruction nor
    the cap touches the rerank texts.
    """

    DEFAULT_BASE_URL = "https://api.nan.builders/v1"

    # The capability-specific credential variable, named in that capability's
    # own error, because a missing key must say which one to set.
    _CAPABILITY_KEY_VARS = {"embed": "NAN_EMBED_API_KEY", "rerank": "NAN_RERANK_API_KEY"}

    def __init__(self, api_key: Optional[str] = None):
        # Shared fallback. The constructor argument keeps winning over
        # NAN_API_KEY, as it always has; a capability-specific variable wins
        # over both because it is the more specific statement of intent.
        shared_key = api_key or os.environ.get("NAN_API_KEY")

        self.embed_base_url = self._resolve_base_url("NAN_EMBED_BASE_URL")
        self.rerank_base_url = self._resolve_base_url("NAN_RERANK_BASE_URL")
        self.embed_api_key = os.environ.get("NAN_EMBED_API_KEY") or shared_key
        self.rerank_api_key = os.environ.get("NAN_RERANK_API_KEY") or shared_key

        self.embed_model = os.environ.get("NAN_EMBED_MODEL", "qwen3-embedding")
        self.rerank_model = os.environ.get("NAN_RERANK_MODEL", "rerank")

        # Shared knobs, deliberately not split: timeout and retry policy are
        # properties of this client, not of one capability.
        self.timeout = float(os.environ.get("NAN_TIMEOUT", "30"))
        self.max_retries = int(os.environ.get("NAN_MAX_RETRIES", "2"))
        self.max_retry_wait = float(os.environ.get("NAN_MAX_RETRY_WAIT", "5"))

    @classmethod
    def _resolve_base_url(cls, capability_var: str) -> str:
        """First match wins: the capability variable, NAN_BASE_URL, then NaN."""
        value = (
            os.environ.get(capability_var)
            or os.environ.get("NAN_BASE_URL")
            or cls.DEFAULT_BASE_URL
        )
        return value.rstrip("/")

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
        if not api_key:
            raise ValueError(
                f"no credential for {capability}: set "
                f"{self._CAPABILITY_KEY_VARS[capability]} or NAN_API_KEY"
            )

        url = f"{base_url}{path}"
        req = urllib.request.Request(
            url,
            data=json.dumps(body).encode("utf-8"),
            headers={
                "Authorization": f"Bearer {api_key}",
                "Content-Type": "application/json",
            },
            method=method,
        )

        # A timeout is mandatory: this module promises graceful degradation, and a
        # hung socket behind that promise is worse than a visible error.
        #
        # Bounded retry on transient statuses. Without it a 429 from the rerank
        # endpoint made the semantic arm degrade to keyword for that query, which
        # is indistinguishable from "the semantic layer found nothing" -- both a
        # robustness bug and a measurement-integrity bug.
        attempt = 0
        while True:
            try:
                with urllib.request.urlopen(req, timeout=self.timeout) as response:
                    return json.loads(response.read().decode("utf-8"))
            except urllib.error.HTTPError as exc:
                transient = exc.code == 429 or 500 <= exc.code < 600
                if not transient or attempt >= self.max_retries:
                    raise
                retry_after = exc.headers.get("Retry-After") if exc.headers else None
                try:
                    delay = float(retry_after) if retry_after else 2.0 ** attempt
                except (TypeError, ValueError):
                    delay = 2.0 ** attempt
                time.sleep(min(delay, self.max_retry_wait))
                attempt += 1

    def embed(
        self, texts: List[str], *, role: str = "document"
    ) -> List[List[float]]:
        if not texts:
            return []

        # API accepts arrays, but we chunk to be safe if needed (though 32K input is large)
        # For simplicity in this module, we assume texts fit or we chunk if we were more robust.
        # Let's implement simple chunking for the embeddings call.
        all_embeddings = []
        for i in range(0, len(texts), 100):
            chunk = texts[i : i + 100]
            # Per text, never the batch: the cap bounds what one vector
            # represents, so a batch of three texts still sends three capped
            # texts, and a query batch is three instructed queries.
            # ``embed_input`` is the same call the cache keys on.
            body = {
                "model": self.embed_model,
                "input": [self.embed_input(text, role=role) for text in chunk],
            }
            resp = self._request(
                "POST",
                "/embeddings",
                body,
                base_url=self.embed_base_url,
                api_key=self.embed_api_key,
                capability="embed",
            )
            
            # OpenAI-compatible response: {"data":[{"index":0,"embedding":[...]}]}
            # Order by `index` inside each chunk: if the service ever returns the
            # items out of order, positionally appending would silently pair every
            # document with the wrong vector and corrupt the ranking.
            data = resp.get("data", [])
            ordered = sorted(data, key=lambda item: item.get("index", 0))
            for item in ordered:
                all_embeddings.append(item.get("embedding", []))
        
        return all_embeddings

    def rerank(self, query: str, docs: List[str]) -> List[Dict[str, Any]]:
        if not docs:
            return []
        
        body = {
            "model": self.rerank_model,
            "query": query,
            "documents": docs,
        }
        resp = self._request(
            "POST",
            "/rerank",
            body,
            base_url=self.rerank_base_url,
            api_key=self.rerank_api_key,
            capability="rerank",
        )

        # Parsing tolerance: accept 'results' or 'data', each item with 'index'/'document_index' 
        # and a score under 'relevance_score'/'score'.
        results_raw = resp.get("results") or resp.get("data")
        if not results_raw:
            return []

        parsed_results = []
        if isinstance(results_raw, list):
            for item in results_raw:
                # Extract index and score
                idx = item.get("index") if item.get("index") is not None else item.get("document_index")
                score = item.get("relevance_score") if item.get("relevance_score") is not None else item.get("score")
                
                if idx is not None and score is not None:
                    parsed_results.append({"index": int(idx), "score": float(score)})
        
        return parsed_results

    def is_available(self) -> bool:
        """Whether this provider can be used.

        Deliberately cheap and offline: it must not perform a network probe,
        because it runs on every ``SmartRetrieval()`` auto-selection. A wrong
        key, a dead endpoint or a rate limit surfaces on the first real call and
        degrades there -- which is where the fallback belongs.

        The embed credential is the one that decides: both ``smart_search``
        and ``find_related`` embed before they can rank anything, so a
        rerank-only configuration would be selected and then fail on every
        single call, hiding the failure instead of reporting it.
        """
        return bool(self.embed_api_key)

    def name(self) -> str:
        return "nan"

    def fingerprint(self) -> str:
        """Provider, embed model and embed endpoint: the vector space itself.

        The rerank endpoint and model are deliberately absent. They produce no
        vectors, so moving rerank must not invalidate a cache of embeddings,
        while moving the embed endpoint or model must.
        """
        return f"{self.name()}:{self.embed_model}:{self.embed_base_url}"

    def rerank_fingerprint(self) -> str:
        """Provider, rerank model and rerank endpoint: the scoring function.

        The counterpart of ``fingerprint()``: everything that can change a
        score, and nothing that cannot. Neither the credential nor any other
        secret is part of it -- a cache file is never allowed to hold one.
        """
        return f"{self.name()}:{self.rerank_model}:{self.rerank_base_url}"


class KeywordProvider(Provider):
    """
    Fallback: keyword-based similarity (pure Python, no deps).
    Uses weighted word overlap for similarity scoring.
    """

    def _tokenize(self, text: str) -> set[str]:
        # Simple tokenizer: lowercase, alphanumeric only
        import re
        return set(re.findall(r"\w+", text.lower()))

    def embed(
        self, texts: List[str], *, role: str = "document"
    ) -> List[List[float]]:
        # The role is accepted and ignored: this provider produces no vectors, so
        # there is no text to instruct. It stays in the signature so the two
        # providers remain interchangeable.
        #
        # KeywordProvider doesn't return dense vectors. 
        # Returning sparse-like representation or empty is tricky for cosine sim.
        # However, the SmartRetrieval class will handle the logic.
        # For consistency with the interface, we might return a dummy/constant vector 
        # but semantic search will be bypassed if this provider is used.
        # Instead, we'll use this as a "null" embedding provider.
        return [[0.0] * 4096 for _ in texts]

    def rerank(self, query: str, docs: List[str]) -> List[Dict[str, Any]]:
        """Always returns empty for KeywordProvider as SmartRetrieval bypasses it."""
        return []

    def is_available(self) -> bool:
        return True

    def name(self) -> str:
        return "keyword"


class OpenAIProvider(Provider):
    """
    Generic: any OpenAI-compatible API.
    Requires 'openai' package to be installed, imported lazily.
    """

    def __init__(self, api_key: Optional[str] = None, base_url: Optional[str] = None, 
                 embed_model: str = "text-embedding-3-small", rerank_model: str = None):
        self.api_key = api_key or os.environ.get("OPENAI_API_KEY")
        self.base_url = base_url or os.environ.get("OPENAI_BASE_URL", "https://api.openai.com/v1").rstrip("/")
        self.embed_model = embed_model
        self.rerank_model = rerank_model
        self.timeout = float(os.environ.get("OPENAI_TIMEOUT", "30"))

    def embed(
        self, texts: List[str], *, role: str = "document"
    ) -> List[List[float]]:
        import openai
        client = openai.OpenAI(api_key=self.api_key, base_url=self.base_url, timeout=self.timeout)
        # Same optional cap and query-side instruction as NaNProvider: the rule
        # belongs to the embedding path a caller can reason about, not to one
        # vendor's provider class.
        resp = client.embeddings.create(
            input=[self.embed_input(text, role=role) for text in texts],
            model=self.embed_model,
        )
        return [data.embedding for data in resp.data]

    def rerank(self, query: str, docs: List[str]) -> List[Dict[str, Any]]:
        # OpenAI doesn't have a native rerank endpoint in the standard SDK common usage, 
        # but many providers do. We'll implement if rerank_model is set via generic POST.
        if not self.rerank_model:
            return []
        
        # Note: This is a fallback implementation for OpenAI-compatible rerankers
        import urllib.request
        import json
        url = f"{self.base_url}/rerank"
        req = urllib.request.Request(
            url,
            data=json.dumps({"query": query, "documents": docs, "model": self.rerank_model}).encode("utf-8"),
            headers={"Authorization": f"Bearer {self.api_key}", "Content-Type": "application/json"},
            method="POST",
        )
        # Mandatory timeout: this provider backs the same graceful-degradation
        # guarantee as NaNProvider, so a silent hang is not acceptable here either.
        with urllib.request.urlopen(req, timeout=self.timeout) as response:
            resp = json.loads(response.read().decode("utf-8"))
            # Same parsing logic as NaNProvider for compatibility
            results_raw = resp.get("results") or resp.get("data")
            parsed = []
            for item in results_raw:
                idx = item.get("index") if item.get("index") is not None else item.get("document_index")
                score = item.get("relevance_score") if item.get("relevance_score") is not None else item.get("score")
                if idx is not None and score is not None:
                    parsed.append({"index": int(idx), "score": float(score)})
            return parsed

    def is_available(self) -> bool:
        return self.api_key is not None

    def name(self) -> str:
        return "openai"

    def fingerprint(self) -> str:
        """Same generic client, env-configurable model and base URL."""
        return f"{self.name()}:{self.embed_model}:{self.base_url}"

    def rerank_fingerprint(self) -> str:
        """Provider, rerank model and base URL: the scoring function."""
        return f"{self.name()}:{self.rerank_model}:{self.base_url}"
