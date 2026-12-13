import sys
import json
import os
import time
import traceback
from typing import Any, Dict, List, Optional, Tuple

# Make src/ importable from this module regardless of the caller's cwd.
_SRC = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'src'))
if _SRC not in sys.path:
    sys.path.insert(0, _SRC)

import telemetry

# Embeddings live next to telemetry, in the one state directory this project
# owns. Without a disk cache every new MCP process re-embeds the whole corpus:
# measured find_related latencies of 6.6 s / 7.4 s / 16 s / 18.9 s for a
# 20-document corpus against 1.8-3.2 s for a 10-candidate smart_search.
DEFAULT_CACHE_PATH = "~/.engram/smart-retrieval/embeddings.json"

# NAN_CACHE_PATH is authoritative when set. These two values (case-insensitive,
# surrounding whitespace ignored) mean "in-memory only, write no file at all".
# Use them to get a cold, uncached run on purpose.
CACHE_DISABLE_VALUES = ("-", "off")


def resolve_cache_path(env_value: Optional[str]) -> Optional[str]:
    """Turn the NAN_CACHE_PATH value into the store's cache_path argument.

    unset or blank  -> the default on-disk cache under ~/.engram/smart-retrieval/
    a path          -> that path, verbatim
    "-" or "off"   -> None: in-memory only, no file is created or read
    """
    value = (env_value or "").strip()
    if not value:
        return os.path.expanduser(DEFAULT_CACHE_PATH)
    if value.lower() in CACHE_DISABLE_VALUES:
        return None
    return value


SMART_SEARCH_DESCRIPTION = "Re-rank memory results by meaning (embeddings, rerank, calibrated fusion). Use it after mem_search on a broad or ambiguous topic, or when mem_search returned too many plausible hits and you need the best few. Its first stage is keyword LIKE over terms of 3+ chars, max 8 terms, no stemming or synonyms: pass 3-8 distinctive terms, not a sentence. Omit keyword_results to let it read Engram's candidate pool read-only, unless that is disabled in settings."
FIND_RELATED_DESCRIPTION = "Find memories semantically related to one observation. With a semantic provider available, give it obs_id and it resolves the observation and its candidate pool from Engram itself; pass content or corpus to supply your own instead. It returns an empty list when it has nothing to compare against — no semantic provider, an unknown observation, no candidates, or a failed Engram read or provider call — so an empty result is not proof that nothing related exists."

def log_error(msg: str):
    sys.stderr.write(f"ERROR: {msg}\n")
    sys.stderr.flush()

def get_smart_retrieval():
    # Add src to path
    current_dir = os.path.dirname(os.path.abspath(__file__))
    src_path = os.path.abspath(os.path.join(current_dir, '..', 'src'))
    if src_path not in sys.path:
        sys.path.insert(0, src_path)
    
    import smart_retrieval
    from providers import NaNProvider, KeywordProvider, OpenAIProvider
    from fusion import RRFFusion, WeightedFusion
    from stores import EmbeddingStore
    from memory import MemoryFactors

    # Load configuration from environment variables
    provider_name = os.environ.get("NAN_PROVIDER", "auto")
    fusion_name = os.environ.get("NAN_FUSION", "weighted")
    rerank_depth = int(os.environ.get("NAN_RERANK_DEPTH", "20"))
    top_k = int(os.environ.get("NAN_TOP_K", "10"))
    cache_path = resolve_cache_path(os.environ.get("NAN_CACHE_PATH"))
    engram_db = os.environ.get("NAN_ENGRAM_DB")
    
    # Determine Provider
    provider = None
    if provider_name == "nan":
        provider = NaNProvider()
    elif provider_name == "keyword":
        provider = KeywordProvider()
    elif provider_name == "openai":
        provider = OpenAIProvider()
    # "auto" is handled by SmartRetrieval's __init__ if provider is None

    # Determine Fusion
    # An unknown fusion name must fail loudly: silently falling back to the
    # default would make the setting a lie and the run unreproducible.
    fusion = None
    if fusion_name == "rrf":
        fusion = RRFFusion()
    elif fusion_name == "weighted":
        fusion = WeightedFusion()
    elif fusion_name == "gated":
        from fusion import GatedFusion
        fusion = GatedFusion(RRFFusion())
    else:
        raise ValueError(
            f"unknown NAN_FUSION={fusion_name!r}; expected weighted | rrf | gated"
        )

    # Determine Store
    store = EmbeddingStore(cache_path=cache_path)

    # Determine MemoryFactors
    memory_factors = MemoryFactors()

    return smart_retrieval.SmartRetrieval(
        provider=provider,
        fusion=fusion,
        store=store,
        rerank_depth=rerank_depth,
        top_k=top_k,
        memory_factors=memory_factors
    )

def get_engram_source():
    # Add src to path
    current_dir = os.path.dirname(os.path.abspath(__file__))
    src_path = os.path.abspath(os.path.join(current_dir, '..', 'src'))
    if src_path not in sys.path:
        sys.path.insert(0, src_path)
    
    import sources
    return sources.EngramSource(db_path=os.environ.get("NAN_ENGRAM_DB") or None)

def get_telemetry() -> telemetry.NullTelemetry:
    """Telemetry is opt-in: only a NAN_TELEMETRY_PATH setting turns it on."""
    return telemetry.get_telemetry(os.environ.get("NAN_TELEMETRY_PATH"))


def _provider_name(retriever, results: List[Dict[str, Any]]) -> str:
    for r in results:
        name = r.get("provider")
        if isinstance(name, str) and name:
            return name
    try:
        return retriever.provider.name()
    except Exception:
        return ""


def run_smart_search(
    query: str,
    keyword_results: Optional[List[Dict[str, Any]]] = None,
    top_k: int = 10,
) -> Tuple[List[Dict[str, Any]], Optional[str]]:
    """The single instrumented execution path for smart_search.

    Both transports (native bridge and MCP server) call this, so telemetry and
    the Engram-candidate fallback cannot drift between them.
    Returns (results, error); exactly one is None.
    """
    retriever = get_smart_retrieval()
    source = "candidates" if keyword_results is not None else None
    use_engram_candidates = os.environ.get("NAN_USE_ENGRAM_CANDIDATES", "true").lower() == "true"
    degraded_reason: Optional[str] = None

    if keyword_results is None and use_engram_candidates:
        source_obj = None
        try:
            source_obj = get_engram_source()
            if not source_obj.is_available():
                return [], "Engram DB is unavailable. Please ensure Engram is running and ~/.engram/engram.db is accessible."
            keyword_results = source_obj.candidates(query, top_k=top_k)
            source = "engram_db"
            if source_obj.last_error:
                # The read never raises; it records what went wrong instead.
                # A broken read returns [] exactly like a legitimately empty
                # pool, so the cause is surfaced here: one stderr line marking
                # the event degraded. What the tool returns does not change.
                kind, _, detail = str(source_obj.last_error).partition(": ")
                if kind == "engram_unavailable":
                    degraded_reason = "engram_unavailable"
                    log_error(f"smart_search: Engram store unavailable ({detail})")
                else:
                    degraded_reason = "engram_read_failed"
                    log_error(f"smart_search: Engram read failed ({detail})")
        except ImportError:
            return [], "Keyword results were requested but EngramSource (src/sources.py) is missing. Please provide keyword_results or install the module."
        except Exception as e:
            return [], f"Error fetching candidates from Engram: {str(e)}"

    if keyword_results is None:
        keyword_results = []
        source = "none"

    started = time.monotonic()
    results = retriever.smart_search(query, keyword_results=keyword_results, top_k=top_k)
    latency_ms = (time.monotonic() - started) * 1000.0

    rank_degraded_reason = next(
        (r["degraded_reason"] for r in results if r.get("degraded_reason")), None
    )
    # A failed Engram read outranks a rank-level degradation: the pool was
    # broken, so whatever the ranking concluded is not the story to tell.
    degraded_reason = degraded_reason or rank_degraded_reason
    get_telemetry().log_event(
        telemetry.event_fields(
            tool="smart_search",
            query=query,
            source=source,
            n_candidates=len(keyword_results),
            results=results,
            provider=_provider_name(retriever, results),
            degraded=degraded_reason is not None,
            degraded_reason=degraded_reason,
            latency_ms=latency_ms,
        )
    )
    return results, None


def run_find_related(
    obs_id: int,
    content: Optional[str] = None,
    corpus: Optional[List[Dict[str, Any]]] = None,
    top_k: int = 5,
) -> Tuple[List[Dict[str, Any]], Optional[str]]:
    """The single instrumented execution path for find_related.

    Resolution contract: what the caller supplies wins as-is; what is missing
    is read here from Engram — the observation row by id, and, when no corpus
    was given, a candidate pool built by the same read-only candidate source
    run_smart_search uses when the caller supplies none. This function stays
    the only place that fetches, so both transports cannot drift apart.
    """
    retriever = get_smart_retrieval()
    source = "candidates" if corpus else "none"
    degraded_reason: Optional[str] = None

    # find_related is a semantic-only operation: a KeywordProvider can never
    # rank it, and the spec (S3) says that case returns []. Every Engram read
    # below exists only when semantic ranking is possible, so skip it there too.
    from providers import KeywordProvider
    can_rank = not isinstance(retriever.provider, KeywordProvider)

    if can_rank and (content is None or not corpus):
        source_obj = None
        try:
            source_obj = get_engram_source()
        except ImportError as e:
            degraded_reason = "engram_unavailable"
            log_error(f"find_related: EngramSource is unavailable ({e})")
        except Exception as e:
            degraded_reason = "engram_read_failed"
            log_error(f"find_related: building EngramSource failed ({type(e).__name__}: {e})")

        if source_obj is not None:
            if not source_obj.is_available():
                degraded_reason = "engram_unavailable"
                log_error(f"find_related: Engram DB unavailable; obs {obs_id} was not resolved")
            else:
                try:
                    if content is None:
                        row = source_obj.get(obs_id)  # None for unknown/deleted ids
                        if row:
                            content = row.get("content")
                    if not corpus and content is not None:
                        # Wider than top_k so the semantic layer orders a real
                        # neighbourhood instead of just the requested count.
                        corpus = source_obj.candidates(content, top_k=max(top_k, 20))
                        source = "engram_db"
                except ImportError as e:
                    degraded_reason = "engram_unavailable"
                    log_error(f"find_related: Engram read is unavailable ({e})")
                except Exception as e:
                    degraded_reason = "engram_read_failed"
                    log_error(f"find_related: Engram read failed ({type(e).__name__}: {e})")
                if degraded_reason is None and source_obj.last_error:
                    # The read never raises; it records what went wrong instead.
                    kind, _, detail = str(source_obj.last_error).partition(": ")
                    if kind == "engram_unavailable":
                        degraded_reason = kind
                        log_error(f"find_related: Engram store unavailable ({detail})")
                    else:
                        degraded_reason = "engram_read_failed"
                        log_error(f"find_related: Engram read failed ({detail})")

    started = time.monotonic()
    try:
        results = retriever.find_related(obs_id, content=content, corpus=corpus, top_k=top_k)
    except Exception as e:
        results = []
        degraded_reason = "provider_error"
        log_error(f"find_related: provider or ranking failed ({type(e).__name__}: {e})")
    latency_ms = (time.monotonic() - started) * 1000.0
    # find_related records why it returned nothing (content_unresolved,
    # no_candidates, only_self, top_k_zero, provider_error, ...). Without it the
    # log could not tell an empty pool from a failed read: both showed
    # n_results 0, n_corpus 0.
    diagnostics = getattr(retriever, "related_diagnostics", None) or {}
    empty_reason = diagnostics.get("reason") if not results else None

    # The retriever's own diagnosis decides whether an empty event is degraded;
    # guessing from "these inputs look rankable" marked a caller-requested
    # top_k=0 as a provider failure. Only the diagnosis may name a failure, and
    # an explainable empty is neither degraded nor loud. A degradation already
    # established by the Engram read outranks this, so it is never overwritten.
    if not results and degraded_reason is None and empty_reason == "provider_error":
        degraded_reason = "provider_error"
        log_error(
            "find_related: provider or ranking failed "
            f"({diagnostics.get('error_type', 'unknown')})"
        )
    get_telemetry().log_event(
        telemetry.event_fields(
            tool="find_related",
            obs_id=obs_id,
            source=source,
            n_candidates=len(corpus) if corpus else 0,
            n_corpus=len(corpus) if corpus else 0,
            results=results,
            provider=_provider_name(retriever, results),
            latency_ms=latency_ms,
            degraded=degraded_reason is not None,
            degraded_reason=degraded_reason,
            empty_reason=empty_reason,
        )
    )
    return results, None


def handle_call(name: str, arguments: Dict[str, Any]) -> Dict[str, Any]:
    if name == "smart_search":
        query = arguments.get("query")
        if not query:
            raise ValueError("Missing required parameter: query")

        results, error = run_smart_search(
            query,
            keyword_results=arguments.get("keyword_results"),
            top_k=arguments.get("top_k", 10),
        )
        if error is not None:
            return {"error": error}
        return {"content": [{"type": "text", "text": json.dumps(results)}]}

    elif name == "find_related":
        obs_id = arguments.get("obs_id")
        if obs_id is None:
            raise ValueError("Missing required parameter: obs_id")

        results, error = run_find_related(
            obs_id,
            content=arguments.get("content"),
            corpus=arguments.get("corpus"),
            top_k=arguments.get("top_k", 5),
        )
        if error is not None:
            return {"error": error}
        return {"content": [{"type": "text", "text": json.dumps(results)}]}

    else:
        raise ValueError(f"Tool '{name}' not found")

def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        
        request_id = None
        try:
            request = json.loads(line)
            request_id = request.get("id")
            method = request.get("method")
            params = request.get("params", {})

            if method == "initialize":
                # Echo the version the client asked for: we implement the common
                # initialize / tools.list / tools.call subset that every published
                # version shares. Pinning a stale constant made a current Pi
                # (which asks for >= 2025-06-18) negotiate down or reject us.
                negotiated = (params.get("protocolVersion") or "2025-06-18")
                response = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "protocolVersion": negotiated,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "smart-retrieval-mcp", "version": "1.0.0"}
                    }
                }
            elif method == "tools/list":
                response = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "tools": [
                            {
                                "name": "smart_search",
                                "description": SMART_SEARCH_DESCRIPTION,
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "query": {"type": "string"},
                                        "top_k": {"type": "integer", "default": 10},
                                        "keyword_results": {"type": "array", "items": {"type": "object"}}
                                    },
                                    "required": ["query"]
                                }
                            },
                            {
                                "name": "find_related",
                                "description": FIND_RELATED_DESCRIPTION,
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {
                                        "obs_id": {"type": "integer"},
                                        "content": {"type": "string"},
                                        "corpus": {"type": "array", "items": {"type": "object"}},
                                        "top_k": {"type": "integer", "default": 5}
                                    },
                                    "required": ["obs_id"]
                                }
                            }
                        ]
                    }
                }
            elif method == "tools/call":
                tool_name = params.get("name")
                tool_args = params.get("arguments", {})
                try:
                    result_data = handle_call(tool_name, tool_args)
                    # If result_data is a dict with 'error', we return it inside the result field
                    # so it's a successful tool call that contains an error message.
                    if isinstance(result_data, dict) and "error" in result_data:
                         response = {
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "result": {"content": [{"type": "text", "text": json.dumps(result_data)}] }
                        }
                    else:
                        response = {
                            "jsonrpc": "2.0",
                            "id": request_id,
                            "result": result_data
                        }
                except Exception as e:
                    response = {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32603, "message": str(e)}
                    }
            elif method == "notifications/initialized":
                continue # Notifications don't require a response
            else:
                if request_id is not None:
                    response = {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32601, "message": f"Method '{method}' not found"}
                    }
                else:
                    continue # Ignore unknown notification

            sys.stdout.write(json.dumps(response) + "\n")
            sys.stdout.flush()

        except json.JSONDecodeError:
            if request_id is not None:
                response = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32700, "message": "Parse error"}
                }
                sys.stdout.write(json.dumps(response) + "\n")
                sys.stdout.flush()
            else:
                log_error("Malformed JSON request (no ID found)")
        except Exception:
            log_error(traceback.format_exc())
            if request_id is not None:
                response = {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32603, "message": "Internal error"}
                }
                sys.stdout.write(json.dumps(response) + "\n")
                sys.stdout.flush()

if __name__ == "__main__":
    main()
