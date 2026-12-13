import hashlib
import inspect
import json
import os
from pathlib import Path
from typing import Any, Dict, List, Optional

# Two values, case-insensitive and whitespace-tolerant, mean "in-memory only,
# write no file at all". `tools/smart_retrieval_mcp.py` uses the same pair for the
# embedding cache; the rerank cache honours them too, so one vocabulary disables
# both and there is no second place to learn.
CACHE_DISABLE_VALUES = ("-", "off")

# The rerank cache has no filename of its own to guess: it is the embedding
# cache's sibling, so it lands in whatever directory that one was put in.
RERANK_CACHE_FILENAME = "rerank.json"

# The role that means "call the provider exactly as it was called before roles
# existed". A document is the default role, so naming it explicitly must not
# change the call shape: the keyword is passed only when a caller states a
# non-default role, and every existing caller and test double then sees exactly
# the call it saw before.
DEFAULT_EMBED_ROLE = "document"


def _accepts_keyword_argument(func: Any, name: str) -> bool:
    """Whether *func* declares the keyword *name* by name.

    The role is a later addition to the provider interface, so a third-party
    provider written against the historical signature -- ``embed(texts)`` /
    ``embed_input(text)`` -- must keep working rather than raising ``TypeError``
    in the middle of a search. When the provider did not declare the keyword, the
    call is made exactly as it was before roles existed.

    A ``**kwargs`` catch-all is deliberately *not* a declaration. That shape is
    how a wrapper forwards arguments it does not know about to a vendor SDK, and a
    role handed to an embeddings client that never asked for one is an error, not
    an instruction. Only an explicit ``role`` parameter counts -- which also
    leaves a ``MagicMock(spec=Provider)``, whose signature is ``(*args,
    **kwargs)``, calling exactly the doubles it always called.

    A callable whose signature cannot be read is treated the same way: calling the
    historical shape is the safe side of that guess.
    """
    try:
        parameters = inspect.signature(func).parameters
    except (TypeError, ValueError):
        return False
    return name in parameters


def resolve_rerank_cache_path(
    env_value: Optional[str], embedding_cache_path: Optional[Any] = None
) -> Optional[str]:
    """Turn the ``NAN_RERANK_CACHE_PATH`` value into the store's cache_path.

    explicit path  -> that path, verbatim
    "-" or "off"   -> None: in-memory only, no file is created or read
    unset / blank  -> next to the embedding cache, in the same directory
                      (``~/.engram/smart-retrieval/rerank.json`` by default)

    The inherited case is what keeps one configuration in charge of both
    caches: a warm embedding cache on disk gets a warm rerank cache beside it,
    and the library default -- an in-memory embedding store, because a library
    must not drop a surprise file in the caller's directory -- keeps the rerank
    cache in memory too.
    """
    value = (env_value or "").strip()
    if value.lower() in CACHE_DISABLE_VALUES:
        return None
    if value:
        return value
    if not embedding_cache_path:
        return None
    return str(Path(embedding_cache_path).with_name(RERANK_CACHE_FILENAME))


class _JsonFileCache:
    """Mechanics shared by the two content-addressed caches.

    One JSON file, one key per answer, atomic save, and nothing in this class
    can fail the retrieval path: a corrupt, unreadable, or wrong-shaped file is
    an empty cache, and a failed write costs only a future recomputation.
    Subclasses own the key derivation, the provider identity and the shape a
    stored answer must have.
    """

    def __init__(self, cache_path: Optional[str] = None):
        self.cache_path = Path(cache_path) if cache_path else None

        self.hits = 0
        self.misses = 0
        self._cache: Dict[str, Any] = {}
        self._load_cache()

    @staticmethod
    def _entry_is_usable(value: Any) -> bool:
        """Whether a loaded value may be served as a cached answer."""
        return True

    def _load_cache(self) -> None:
        """Load the cache, or start empty when it cannot be read.

        The cache is a pure optimisation: an unreadable, corrupt, or wrongly
        shaped file is an empty cache, never an error in the retrieval path,
        and never a message on stdout (which carries the MCP protocol).
        """
        if not self.cache_path:
            return
        try:
            with open(self.cache_path, "r", encoding="utf-8") as f:
                loaded = json.load(f)
        except (OSError, ValueError):
            # OSError covers missing file, permission denied, a directory in the
            # way; ValueError covers JSONDecodeError and undecodable bytes.
            self._cache = {}
            return
        if isinstance(loaded, dict) and all(
            self._entry_is_usable(value) for value in loaded.values()
        ):
            self._cache = loaded
        else:
            self._cache = {}

    def _save_cache(self) -> None:
        """Persist the cache atomically, tolerating any write failure.

        Keys are content-addressed by the provider's identity fingerprint, so
        an entry can never go stale for the same input and the same function,
        and no TTL or size cap is needed.

        Two guarantees, both load-bearing for the retrieval path:

        * the write goes to a temporary file in the same directory and is moved
          into place with ``os.replace``, so a concurrent reader sees either
          the previous cache or the new one, never a half-written file;
        * nothing raises. A failed write costs only a future recomputation, and
          an unserialisable value is a failed write like any other.
        """
        if not self.cache_path:
            return
        # Same directory (a rename across filesystems is not atomic) and a name
        # no reader will mistake for the cache itself.
        temp_path = self.cache_path.with_name(f".{self.cache_path.name}.{os.getpid()}.tmp")
        try:
            self.cache_path.parent.mkdir(parents=True, exist_ok=True)
            with open(temp_path, "w", encoding="utf-8") as f:
                json.dump(self._cache, f, indent=2)
            os.replace(temp_path, self.cache_path)
        except (OSError, TypeError, ValueError):
            # Read-only volume, path blocked by a file, disk full, or a value
            # json cannot encode: keep serving from memory instead of failing
            # the search, and leave no debris behind.
            try:
                os.unlink(temp_path)
            except OSError:
                pass

    @staticmethod
    def _provider_identity(provider: Any, fingerprint_method: str) -> str:
        """The provider's own statement of which function produced the answer.

        The fingerprint is opt-in: third-party providers that only implement
        ``name()`` keep working with the historical key, and a provider whose
        fingerprint is not a usable string falls back the same way rather than
        poisoning the cache with an unstable key.
        """
        fingerprint = getattr(provider, fingerprint_method, None)
        if callable(fingerprint):
            value = fingerprint()
            if isinstance(value, str) and value:
                return value
        return provider.name()

    def stats(self) -> Dict[str, int]:
        return {
            "hits": self.hits,
            "misses": self.misses,
            "size": len(self._cache)
        }


class EmbeddingStore(_JsonFileCache):
    """
    Caches embeddings using content hashes to avoid redundant API calls.
    """

    def __init__(self, cache_path: Optional[str] = None):
        """
        Args:
            cache_path: Optional path to a JSON cache file for persistence across
                processes. When omitted the cache is in-memory only: a library must
                not drop a surprise file in whatever directory the caller happens to
                run from. In-memory still gives the win that matters -- the corpus is
                embedded once and reused for every query in the process.
        """
        super().__init__(cache_path)

    def _compute_hash(self, model: str, text: str) -> str:
        return hashlib.sha256(f"{model}:{text}".encode("utf-8")).hexdigest()

    @staticmethod
    def _embed_input(provider: Any, text: str, role: str) -> str:
        """The text the provider will actually send, used as the key's text.

        Both knobs -- the cap and the query-side instruction -- are read here,
        before the hash, because a cached vector belongs to the text the endpoint
        saw: keying on the caller's original text would serve, for a truncated or
        instruction-prefixed request, a vector computed from some other text -- a
        wrong answer rather than a slow one. Turning either knob off therefore
        re-embeds instead of reusing, and changing either one is a miss.

        *role* travels with the text because the instruction applies to queries
        only: the cache must key on what that role made the text become.

        This is the provider's own statement of what it sends, so it must agree
        with ``embed()`` -- the request is built there, with the same call, and
        the text handed to it is the caller's own so preparation happens once.

        A provider with no ``embed_input`` -- or one that predates roles (a third
        party implementing only the abstract methods) -- sends its text
        unchanged, exactly as before, so every existing cache key stays
        byte-identical.
        """
        prepare = getattr(provider, "embed_input", None)
        if callable(prepare):
            if role != DEFAULT_EMBED_ROLE and _accepts_keyword_argument(prepare, "role"):
                sent = prepare(text, role=role)
            else:
                sent = prepare(text)
            if isinstance(sent, str):
                return sent
        return text

    @staticmethod
    def _embed(provider: Any, texts: List[str], role: str) -> List[List[float]]:
        """Call the provider's ``embed()``, in its own shape.

        *texts* are the caller's texts, unprepared: ``embed()`` prepares what it
        sends, and preparing here as well would prefix an instruction twice while
        the key stayed computed from one -- a request the cache would never match
        again. The provider rebuilds exactly the text ``_embed_input()`` hashed.

        The role keyword is passed only when the caller states a non-default one,
        so a provider written against the historical signature -- or a test double
        that records its arguments -- sees the call it always saw. A provider that
        cannot take the keyword is called positionally for a query too: it applies
        no instruction, and the key was computed from the text it really receives.
        """
        embed = provider.embed
        if role != DEFAULT_EMBED_ROLE and _accepts_keyword_argument(embed, "role"):
            return embed(texts, role=role)
        return embed(texts)

    @staticmethod
    def _identity(provider: Any) -> str:
        """The part of the key that identifies the embedding function itself."""
        return _JsonFileCache._provider_identity(provider, "fingerprint")

    def vectors(
        self, provider: Any, texts: List[str], *, role: str = DEFAULT_EMBED_ROLE
    ) -> List[List[float]]:
        """
        Returns vectors for given texts, using cache if available.

        *role* says what the texts are for -- ``"query"`` for a text the caller
        searches with, ``"document"`` for content it searches over -- and is
        passed through to the provider, which applies the query-side instruction
        to queries only. The default is ``"document"``, so a caller that does
        not state a role sends exactly what it always sent.

        *texts* is never mutated. With both knobs off (and no role stated),
        every key and request is byte-identical to the historical behaviour.
        """
        model_name = self._identity(provider)
        # Both knobs bite here, before the hash: the key's text must be the text
        # the endpoint receives, never the text the caller passed in.
        sent_texts = [self._embed_input(provider, text, role) for text in texts]

        results: List[List[float]] = []
        missing_indices: List[int] = []
        missing_texts: List[str] = []
        hashes: List[str] = []

        for i, text in enumerate(sent_texts):
            h = self._compute_hash(model_name, text)
            hashes.append(h)
            if h in self._cache:
                results.append(self._cache[h])
                self.hits += 1
            else:
                results.append([]) # Placeholder
                missing_indices.append(i)
                # The caller's own text, not the prepared one: the provider
                # prepares what it sends (cap, then a query instruction) and
                # preparing it twice would prefix the instruction twice. It
                # reproduces exactly the text hashed above, which is what keeps
                # the request and the key in agreement.
                missing_texts.append(texts[i])
                self.misses += 1

        if missing_indices:
            # Call provider for missing ones. The role travels with the batch:
            # a query batch is instructed, a document batch is not.
            new_vectors = self._embed(provider, missing_texts, role)
            
            for idx, vec in zip(missing_indices, new_vectors):
                # The hash computed above is this exact text's key; recomputing
                # it here was the only place the key could drift.
                self._cache[hashes[idx]] = vec
                results[idx] = vec

            self._save_cache()

        return results


class RerankStore(_JsonFileCache):
    """Caches rerank scores so the same query over the same documents is free.

    The rerank is one request per query and used to be paid on every call:
    telemetry showed one observation queried eight times, re-reranked each time,
    at a median of 7 s. The key covers everything that can change a score --
    the provider's rerank fingerprint (endpoint and model) plus the query text
    and every document's content -- so the cache is quality-neutral by
    construction: a hit can only remove the latency, never move a number.

    Scores are stored and returned exactly as the endpoint produced them, in
    the order it produced them: the caller maps them back onto its own
    candidate list by position and by index.
    """

    def __init__(self, cache_path: Optional[str] = None):
        """
        Args:
            cache_path: Optional path to a JSON cache file, persisted across
                processes. Omitted means in-memory only, matching
                ``EmbeddingStore``: a library does not create files unasked.
        """
        super().__init__(cache_path)

    @staticmethod
    def _entry_is_usable(value: Any) -> bool:
        """A stored answer is a list of ``{"index": int, "score": float}``."""
        if not isinstance(value, list):
            return False
        for item in value:
            if not isinstance(item, dict):
                return False
            index = item.get("index")
            score = item.get("score")
            if not isinstance(index, int) or isinstance(index, bool):
                return False
            if not isinstance(score, (int, float)) or isinstance(score, bool):
                return False
        return True

    @staticmethod
    def _identity(provider: Any) -> str:
        """The rerank function itself: provider, rerank model, rerank endpoint.

        Deliberately a separate fingerprint from ``fingerprint()``: the two
        capabilities resolve their endpoints independently, and widening the
        embedding identity with a rerank knob would invalidate every existing
        embedding cache for a change that cannot move a vector.
        """
        return _JsonFileCache._provider_identity(provider, "rerank_fingerprint")

    def _compute_hash(self, identity: str, query: str, documents: List[str]) -> str:
        # JSON, not string concatenation: the boundary between the query and
        # each document must not be forgeable (["ab", "c"] vs ["a", "bc"]).
        payload = json.dumps(
            [identity, query, list(documents)], ensure_ascii=False, separators=(",", ":")
        )
        return hashlib.sha256(payload.encode("utf-8")).hexdigest()

    @staticmethod
    def _copy(entries: List[Dict[str, Any]]) -> List[Dict[str, Any]]:
        """Hand the caller its own dicts, so a mutation cannot rewrite the cache."""
        return [dict(item) for item in entries]

    def scores(
        self, provider: Any, query: str, documents: List[str]
    ) -> List[Dict[str, Any]]:
        """The endpoint's ranking of *documents* for *query*, from cache if warm.

        A miss delegates to ``provider.rerank()``; a hit returns the stored
        scores untouched. Provider failures propagate, exactly as they did
        before the cache existed: the retrieval path already degrades there.
        """
        if not documents:
            return []

        key = self._compute_hash(self._identity(provider), query, documents)
        cached = self._cache.get(key)
        if cached is not None:
            self.hits += 1
            return self._copy(cached)

        self.misses += 1
        results = provider.rerank(query, list(documents))
        if not isinstance(results, list) or not self._entry_is_usable(results):
            # Nothing safe to store: hand back what the provider said, exactly
            # as an uncached caller would have received it.
            return results
        self._cache[key] = results
        self._save_cache()
        return self._copy(results)
