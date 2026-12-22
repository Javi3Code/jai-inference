#!/usr/bin/env python3
"""Reproducible load benchmark for the jai-inference provider endpoints.

Stdlib only. Named profiles (low/mid/high) drive an OpenAI-compatible
`/v1/chat/completions` endpoint with a fixed small prompt set and report
per-request latency percentiles, throughput, and error counts by status,
written as a JSON results document with host facts.

Hard constraints (enforced here, documented in bench/README.md):
  * The harness only LOADS endpoints that are already running. It never
    starts a server, never touches launchd, never binds a port except the
    in-process stub used by --stub self-tests.
  * Max concurrency 8, max duration 60 s per profile (host budget).
  * Never retries on its own: it measures what the target answers.
  * Never invents or prints a credential: the only auth it can send is an
    explicit --header or a --auth-env variable name (the value is read from
    the environment at run time and never recorded).

Usage examples:
  python3 bench/load_bench.py --endpoint http://127.0.0.1:8082 \
      --profile low --profile mid --model qwen4
  NAN_API_KEY=... python3 bench/load_bench.py \
      --endpoint http://127.0.0.1:8083 --profile low --model glm5.3-flash \
      --auth-env NAN_API_KEY
"""

import argparse
import atexit
import json
import math
import os
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor

# --- hard caps (host budget; see bench/README.md) -------------------------
MAX_CONCURRENCY = 8
MAX_PROFILE_SECONDS = 60
# Upper bound on --requests-per-level: ThreadPoolExecutor.map submits every
# task up front, so an unbounded value would queue that many callables and
# futures before the deadline gate can drop them. 1000 is 100x the default
# and far beyond what the 60 s per-profile deadline can complete at any
# realistic LLM latency, so the cap cannot cut off a measurable run.
MAX_REQUESTS_PER_LEVEL = 1000

# Exit statuses (documented in bench/README.md):
#   0  measured run completed with at least one completed request
#   2  argument error, or output setup/write failure (results may be partial)
#   3  endpoint not measured: GET /healthz did not answer 200
#   4  measured run completed but every request failed (zero completed)
EXIT_OK = 0
EXIT_SETUP_ERROR = 2
EXIT_NOT_MEASURED = 3
EXIT_ALL_FAILED = 4

# Truncation limit for the /healthz error body snippet recorded in the
# not-measured document (status + snippet; never a credential).
HEALTH_ERROR_BODY_LIMIT = 200

# Named profiles: profile name -> concurrency levels (each level runs
# requests_per_level requests, all levels share the 60 s profile deadline).
PROFILES = {
    "low": [1, 2],
    "mid": [4],
    "high": [8],
}

# Fixed small prompt set, cycled round-robin across requests.
PROMPTS = [
    "Reply with ok.",
    "Say hello in one word.",
    "What is 2+2? Answer with the number only.",
]

DEFAULT_MAX_TOKENS = 32
DEFAULT_TIMEOUT_S = 60.0
DEFAULT_REQUESTS_PER_LEVEL = 10
HEALTHZ_TIMEOUT_S = 5.0


# --- pure helpers (unit-tested) -------------------------------------------

def percentile(sorted_values, q):
    """Nearest-rank percentile of a non-empty sorted list, q in (0, 1]."""
    k = max(0, math.ceil(q * len(sorted_values)) - 1)
    return sorted_values[k]


def count_statuses(statuses):
    """Count HTTP statuses exactly, keyed by their string form (JSON-friendly):
    {"200": n, "429": n, ...}."""
    counts = {}
    for s in statuses:
        key = str(s)
        counts[key] = counts.get(key, 0) + 1
    return counts


def build_payload(model, prompt, max_tokens):
    return json.dumps({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
    }).encode("utf-8")


def collect_host_facts():
    """Memory size, free-memory estimate, git sha, python version.

    Best-effort, per field: any probe that fails records None for that
    field rather than dropping the whole block. A vm_stat header variant
    that breaks one field (e.g. the page size) leaves the other fields
    parsed and usable.
    """
    facts = {"memsize_bytes": None, "page_size_bytes": None,
             "free_pages": None, "inactive_pages": None,
             "free_estimate_bytes": None, "git_sha": None,
             "python": sys.version.split()[0]}
    try:
        facts["memsize_bytes"] = int(subprocess.run(
            ["sysctl", "-n", "hw.memsize"], capture_output=True, text=True,
            timeout=5, check=True).stdout.strip())
    except Exception:
        pass
    vm_out = None
    try:
        vm_out = subprocess.run(["vm_stat"], capture_output=True, text=True,
                                timeout=5, check=True).stdout
    except Exception:
        pass
    if vm_out is not None:
        page_size = None
        pages = {}
        try:
            for line in vm_out.splitlines():
                if "page size of" in line:
                    try:
                        page_size = int(line.split("page size of")[1]
                                        .split("bytes")[0].strip())
                    except (ValueError, IndexError):
                        page_size = None  # header variant: keep the rest usable
                elif ":" in line:
                    name, _, rest = line.partition(":")
                    rest = rest.strip().rstrip(".")
                    if rest.isdigit():
                        try:
                            pages[name.strip()] = int(rest)
                        except ValueError:
                            # Digit-like but not int-able (e.g. a superscript
                            # digit): this field stays None, the rest parses.
                            pass
        except Exception:
            # Whole-block guard (findings R3-001/R4-001): no vm_stat variant
            # may raise out of collect_host_facts and abort the run; the vm
            # fields degrade to None and the other facts stay usable.
            page_size = None
            pages = {}
        facts["page_size_bytes"] = page_size
        facts["free_pages"] = pages.get("Pages free")
        facts["inactive_pages"] = pages.get("Pages inactive")
        if page_size and facts["free_pages"] is not None:
            facts["free_estimate_bytes"] = facts["free_pages"] * page_size
    try:
        facts["git_sha"] = subprocess.run(
            ["git", "rev-parse", "HEAD"], capture_output=True, text=True,
            timeout=5, check=True).stdout.strip() or None
    except Exception:
        pass
    return facts


def result_filename(profile=None, endpoint=None, not_measured=False):
    """Unique results filename for one run.

    Keyed on the UTC second, the profile and the endpoint slug, plus 8 hex
    chars of randomness, so two runs of the same profile and endpoint inside
    one second never overwrite each other (the not-measured path keys on the
    timestamp alone otherwise).
    """
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    uniq = uuid.uuid4().hex[:8]
    if not_measured:
        return "%s_not-measured_%s.json" % (stamp, uniq)
    slug = ((endpoint or "")
            .replace("https://", "").replace("http://", "")
            .replace(":", "_").replace("/", "_"))
    return "%s_%s_%s_%s.json" % (stamp, profile, slug, uniq)


# --- measurement ------------------------------------------------------------

def one_request(url, payload, headers, timeout):
    """Send exactly one POST. Never retries. Returns a result dict."""
    req = urllib.request.Request(url, data=payload, headers=headers, method="POST")
    start = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            resp.read()
            return {
                "status": resp.status,
                "latency_ms": (time.perf_counter() - start) * 1000.0,
                "retry_after": resp.headers.get("Retry-After"),
            }
    except urllib.error.HTTPError as e:
        e.read()
        return {
            "status": e.code,
            "latency_ms": (time.perf_counter() - start) * 1000.0,
            "retry_after": e.headers.get("Retry-After"),
        }
    except Exception as e:
        return {
            "status": None,
            "latency_ms": (time.perf_counter() - start) * 1000.0,
            "retry_after": None,
            "error": "%s: %s" % (type(e).__name__, e),
        }


def run_level(url, payloads, headers, concurrency, requests, deadline,
              timeout=DEFAULT_TIMEOUT_S):
    """Run one concurrency level. Requests past the deadline are skipped,
    never sent. A request that was in flight when the deadline passed and
    completed after it is attributed to the harness budget
    (`deadline_overrun`), not to the target: the per-request timeout is a
    socket timeout that restarts for each socket operation, so an in-flight
    request can still cross the deadline. Returns the level's aggregate
    dict."""
    started = time.perf_counter()
    results = []
    skipped = 0
    overrun = 0

    def task(idx):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return ("skipped", None)
        payload = payloads[idx % len(payloads)]
        # Cap the per-request timeout by the remaining profile deadline so a
        # hung request cannot push the profile far past its duration cap.
        result = one_request(url, payload, headers, min(timeout, remaining))
        if time.monotonic() > deadline:
            # Completed after the profile deadline: the harness budget ran
            # out, not the target. Do not book it as a target measurement.
            return ("overrun", None)
        return ("result", result)

    with ThreadPoolExecutor(max_workers=concurrency) as pool:
        for kind, r in pool.map(task, range(requests)):
            if kind == "skipped":
                skipped += 1
            elif kind == "overrun":
                overrun += 1
            else:
                results.append(r)
    wall_s = time.perf_counter() - started

    statuses = [r["status"] for r in results if r["status"] is not None]
    transport_errors = sum(1 for r in results if r["status"] is None)
    latencies = sorted(r["latency_ms"] for r in results)
    completed = len(statuses)
    # External review 0.2.0 S3: `completed`/the response rate count every
    # answered response, including 429/5xx — honest about what was
    # measured, but not about useful work. Split the rate: successful_rps
    # counts only 2xx answers.
    successful = sum(1 for s in statuses if 200 <= s < 300)
    return {
        "concurrency": concurrency,
        "wall_s": round(wall_s, 3),
        "attempted": requests,
        "completed": completed,
        "deadline_skipped": skipped,
        "deadline_overrun": overrun,
        "transport_errors": transport_errors,
        "status_counts": count_statuses(statuses),
        "latency_ms": ({
            "p50": round(percentile(latencies, 0.50), 1),
            "p95": round(percentile(latencies, 0.95), 1),
            "p99": round(percentile(latencies, 0.99), 1),
        } if latencies else None),
        "response_rps": round(completed / wall_s, 2) if wall_s > 0 else 0.0,
        "successful_rps": round(successful / wall_s, 2) if wall_s > 0 else 0.0,
        "retry_after_seen": sorted({r["retry_after"] for r in results
                                    if r["retry_after"]}),
        "error_samples": [r["error"] for r in results
                          if r.get("error")][:3],
    }


def probe_health(endpoint):
    """GET /healthz on the endpoint. Returns {"healthz_status": int|None,
    "healthz_error": str|None}. A non-200 HTTP answer records the status and
    a truncated body snippet so an operator can tell an endpoint that is up
    but unhealthy from one that is unreachable; the snippet is never a
    credential (it is the endpoint's own health answer)."""
    url = endpoint.rstrip("/") + "/healthz"
    try:
        with urllib.request.urlopen(url, timeout=HEALTHZ_TIMEOUT_S) as resp:
            return {"healthz_status": resp.status, "healthz_error": None}
    except urllib.error.HTTPError as e:
        detail = ""
        truncated = False
        try:
            raw = e.read(HEALTH_ERROR_BODY_LIMIT + 1)
            # Truncation is decided on the byte bound, not the decoded
            # character count (finding R3-truncation-marker-missed): a
            # multi-byte body cut at the byte bound decodes to far fewer
            # characters than the limit, so a character test would miss it.
            truncated = len(raw) > HEALTH_ERROR_BODY_LIMIT
            detail = raw[:HEALTH_ERROR_BODY_LIMIT].decode(
                "utf-8", "replace").strip()
        except Exception:
            detail = ""
        finally:
            # Release the connection deterministically on the failure path
            # (finding R3-health-body-unclosed). Guarded (advisory L9
            # item 5): a close() failure must not mask the original read
            # error or escape probe_health — the health dict is still
            # returned with the degraded detail.
            try:
                e.close()
            except Exception:
                pass
        if truncated:
            detail = detail + "..."
        return {"healthz_status": e.code,
                "healthz_error": "HTTP %d: %s" % (e.code, detail or "<empty body>")}
    except Exception as e:
        return {"healthz_status": None, "healthz_error": "%s: %s" % (type(e).__name__, e)}


# Aggregate keys every level must carry (advisory L9 item 6: a level
# missing one raises an explicit named error, never a bare KeyError and
# never a fabricated zero).
_SUMMARY_FIELDS = ("completed", "attempted", "deadline_skipped",
                   "deadline_overrun", "transport_errors")


def summarize_levels(levels):
    """Totals derived from the level aggregates. Recomputed from the current
    levels on every write (finding R3-final-doc-unproved) so a document
    never freezes totals from the empty build-time levels list. A level
    missing a required aggregate key raises an explicit ValueError naming
    the level index and the key (advisory L9 item 6)."""
    totals = {"levels": len(levels)}
    for field in _SUMMARY_FIELDS:
        totals[field] = 0
    for i, lv in enumerate(levels):
        for field in _SUMMARY_FIELDS:
            if field not in lv:
                raise ValueError(
                    "level %d is missing required aggregate key %r"
                    % (i, field))
            totals[field] += lv[field]
    return totals


def build_result_document(profile, endpoint, model, prompts, max_tokens,
                          timeout_s, requests_per_level, auth_source,
                          health, levels, host, provenance="live-endpoint"):
    return {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "measured": True,
        "provenance": provenance,  # "live-endpoint" | "stub-self-test"
        "profile": profile,
        "endpoint": endpoint,
        "health": health,
        "model": model,
        "prompts": prompts,
        "max_tokens": max_tokens,
        "timeout_s": timeout_s,
        "requests_per_level": requests_per_level,
        "auth": {"source": auth_source},  # never a value
        "host": host,
        "totals": summarize_levels(levels),
        "levels": levels,
    }


# In-flight atomic-write temp files, swept at interpreter exit so a path
# that skips the local cleanup cannot leak them (advisory L9 item 8).
# Residual window: SIGKILL, default-SIGTERM and power loss never run
# atexit handlers, so those can still leave a dot-prefixed
# .load_bench_tmp_*.json in the results directory. Harmless: the file is
# never a results document and nothing reads it back.
_pending_tmp_files = set()
_pending_tmp_lock = threading.Lock()
_atexit_registered = False


def _register_tmp_file(path):
    """Track an in-flight temp file and ensure the exit sweep is armed."""
    global _atexit_registered
    with _pending_tmp_lock:
        _pending_tmp_files.add(path)
        if not _atexit_registered:
            _atexit_registered = True
            atexit.register(_sweep_tmp_files)


def _deregister_tmp_file(path):
    with _pending_tmp_lock:
        _pending_tmp_files.discard(path)


def _sweep_tmp_files():
    """Remove any still-registered temp files (interpreter-exit sweep)."""
    with _pending_tmp_lock:
        paths = list(_pending_tmp_files)
        _pending_tmp_files.clear()
    for p in paths:
        try:
            os.unlink(p)
        except OSError:
            pass


def write_results_atomic(path, doc):
    """Write the results document atomically (finding R4-001): serialize the
    full document, write it to a temp file in the same directory, fsync the
    temp file, os.replace it onto the target, then fsync the directory so
    the rename itself is durable (advisory L9 item 7). A failed write (e.g.
    ENOSPC mid-write) preserves the previous on-disk content instead of
    truncating it. The temp file is registered for the exit sweep so it
    cannot leak on exception paths (advisory L9 item 8). The directory
    fsync runs after the rename, outside the temp-cleanup scope: once the
    rename succeeded the file is on disk, so a directory-fsync failure
    (e.g. EINVAL on a filesystem without directory fsync) is reported as a
    distinct durability warning on stderr, never as a write failure."""
    data = json.dumps(doc, indent=2)
    directory = os.path.dirname(os.path.abspath(path))
    tmp = os.path.join(directory, ".load_bench_tmp_%s.json" % uuid.uuid4().hex[:8])
    _register_tmp_file(tmp)
    try:
        with open(tmp, "w") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())  # durable temp content before the rename
        os.replace(tmp, path)
    except BaseException:
        _deregister_tmp_file(tmp)
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    _deregister_tmp_file(tmp)
    # Durability step, not a write step: the file is already on disk. A
    # failure here must not be reported as "cannot write results file"
    # (advisory follow-up, lineage review-65b758aad361eec6).
    try:
        dir_fd = os.open(directory, os.O_RDONLY)
        try:
            os.fsync(dir_fd)  # durable rename
        finally:
            os.close(dir_fd)
    except OSError as e:
        print("WARNING: results file %s was written but the directory "
              "fsync failed (%s: %s) — the file exists, but the rename may "
              "not survive a host crash" % (path, type(e).__name__, e),
              file=sys.stderr)


# --- stub self-test mode ----------------------------------------------------

def start_stub(delay_ms=10):
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length") or 0)
            if length:
                self.rfile.read(length)
            time.sleep(delay_ms / 1000.0)
            answer = {
                "id": "chatcmpl-stub", "object": "chat.completion",
                "model": "stub", "choices": [],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1,
                          "total_tokens": 2},
            }
            payload = json.dumps(answer).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, fmt, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server


# --- CLI ---------------------------------------------------------------------

def parse_args(argv):
    p = argparse.ArgumentParser(
        prog="load_bench.py",
        description="Reproducible load benchmark for the jai-inference "
                    "provider endpoints. Loads only running endpoints; never "
                    "starts a server; never retries; never records a "
                    "credential value.")
    p.add_argument("--endpoint",
                   help="base URL of the endpoint to load, e.g. "
                        "http://127.0.0.1:8082 (the omlx proxy) or "
                        "http://127.0.0.1:8083 (the nan relay); required "
                        "unless --stub")
    p.add_argument("--profile", action="append", default=[],
                   metavar="NAME",
                   help="named profile to run, repeatable: low (c1-2), "
                        "mid (c4), high (c8), or all. Default: low")
    p.add_argument("--model", required=True, help="model name for the payload")
    p.add_argument("--max-tokens", type=int, default=DEFAULT_MAX_TOKENS)
    p.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S,
                   help="per-request timeout in seconds")
    p.add_argument("--requests-per-level", type=int,
                   default=DEFAULT_REQUESTS_PER_LEVEL,
                   help="requests per level, 1..%d (default %d); the upper "
                        "bound keeps the executor queue bounded" % (
                            MAX_REQUESTS_PER_LEVEL, DEFAULT_REQUESTS_PER_LEVEL))
    p.add_argument("--header", action="append", default=[],
                   metavar='"Name: value"',
                   help="extra request header, repeatable (e.g. a caller "
                        "credential); the harness never invents one")
    p.add_argument("--auth-env", metavar="VAR",
                   help="read a bearer credential from environment variable "
                        "VAR and send it as Authorization: Bearer <value>; "
                        "the value is never printed or recorded")
    p.add_argument("--out-dir", default=None,
                   help="directory for the JSON results file "
                        "(default: bench/results/)")
    p.add_argument("--stub", action="store_true",
                   help="self-test: run against an in-process stub server "
                        "instead of a live endpoint (harness verification "
                        "only, not a provider measurement)")
    args = p.parse_args(argv)

    if not args.endpoint and not args.stub:
        p.error("--endpoint is required unless --stub is given")
    if args.stub and args.endpoint:
        p.error("--endpoint and --stub are mutually exclusive: --stub picks "
                "the target")
    if not args.profile:
        args.profile = ["low"]
    if "all" in args.profile:
        args.profile = ["low", "mid", "high"]
    unknown = [x for x in args.profile if x not in PROFILES]
    if unknown:
        p.error("unknown profile(s): %s (known: %s)"
                % (", ".join(unknown), ", ".join(sorted(PROFILES))))
    if args.requests_per_level < 1:
        p.error("--requests-per-level must be >= 1")
    if args.requests_per_level > MAX_REQUESTS_PER_LEVEL:
        p.error("--requests-per-level must be <= %d (got %d): the executor "
                "queue is bounded to keep a huge value from queueing that "
                "many tasks before the deadline gate can drop them. The cap "
                "is a hard limit by design (no CLI override): to change it, "
                "edit MAX_REQUESTS_PER_LEVEL in bench/load_bench.py and "
                "accept the executor-queue risk"
                % (MAX_REQUESTS_PER_LEVEL, args.requests_per_level))
    if args.max_tokens < 1:
        p.error("--max-tokens must be >= 1")
    if args.timeout <= 0:
        p.error("--timeout must be > 0")
    args.headers = {"Content-Type": "application/json"}
    for i, raw in enumerate(args.header):
        if ":" not in raw:
            # Never echo the argument: a credential-bearing header with a
            # missing colon would otherwise print its value to stderr.
            p.error('--header argument #%d is malformed: missing ":" separator '
                    '(the argument value is not shown; fix position %d)'
                    % (i + 1, i + 1))
        name, _, value = raw.partition(":")
        args.headers[name.strip()] = value.strip()
    args.auth_source = None
    if args.auth_env:
        value = os.environ.get(args.auth_env, "")
        if not value:
            p.error("--auth-env %s: environment variable is unset or empty"
                    % args.auth_env)
        args.headers["Authorization"] = "Bearer " + value
        args.auth_source = "env:%s" % args.auth_env
    return args


def render_table(doc):
    lines = [
        "# load_bench: profile %s vs %s (model %s)" % (
            doc["profile"], doc["endpoint"], doc["model"]),
        "",
        "| level | wall_s | completed | statuses | p50_ms | p95_ms | "
        "p99_ms | response_rps | successful_rps | skipped | transport_err |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for lv in doc["levels"]:
        lat = lv["latency_ms"] or {}
        lines.append(
            "| %d | %g | %d/%d | %s | %s | %s | %s | %g | %g | %d | %d |" % (
                lv["concurrency"], lv["wall_s"], lv["completed"],
                lv["attempted"],
                json.dumps(lv["status_counts"]),
                lat.get("p50", "-"), lat.get("p95", "-"), lat.get("p99", "-"),
                lv["response_rps"], lv["successful_rps"],
                lv["deadline_skipped"], lv["transport_errors"]))
    return "\n".join(lines)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    out_dir = args.out_dir or os.path.join(
        os.path.dirname(os.path.abspath(__file__)), "results")
    try:
        os.makedirs(out_dir, exist_ok=True)
    except OSError as e:
        print("ERROR: cannot create output directory %s: %s"
              % (out_dir, e), file=sys.stderr)
        return EXIT_SETUP_ERROR

    # Host facts are sampled once per run, at run start (advisory L9
    # item 1): the run is one measurement event against one host state;
    # re-sampling per profile mixed host states inside a single run.
    host_facts = collect_host_facts()

    if args.stub:
        server = start_stub()
        endpoint = "http://127.0.0.1:%d" % server.server_port
        health = {"healthz_status": None, "healthz_error": "stub: no healthz"}
    else:
        server = None
        endpoint = args.endpoint.rstrip("/")
        health = probe_health(endpoint)
        if health["healthz_status"] != 200:
            # Not measured: the endpoint is not up. Record, do not start it.
            # Provenance is wired on this write path too (finding R3-003):
            # a self-test artifact must never be labelled a live measurement.
            doc = build_result_document(
                profile="+".join(args.profile), endpoint=endpoint,
                model=args.model, prompts=PROMPTS, max_tokens=args.max_tokens,
                timeout_s=args.timeout,
                requests_per_level=args.requests_per_level,
                auth_source=args.auth_source, health=health, levels=[],
                host=host_facts,
                provenance=("stub-self-test" if args.stub
                            else "live-endpoint"))
            doc["measured"] = False
            doc["reason"] = ("endpoint not measured: GET /healthz did not "
                             "answer 200 (status=%s error=%s); the harness "
                             "never starts a server" % (
                                 health["healthz_status"],
                                 health["healthz_error"]))
            path = os.path.join(out_dir, result_filename(not_measured=True))
            try:
                with open(path, "w") as f:
                    json.dump(doc, f, indent=2)
            except OSError as e:
                print("ERROR: cannot write not-measured record %s: %s"
                      % (path, e), file=sys.stderr)
                return EXIT_SETUP_ERROR
            except Exception as e:
                # Non-OSError (e.g. a serialization bug): a harness error,
                # not a disk failure. Classified and reported, never
                # silently swallowed (advisory L9 item 4); control-flow
                # exceptions (KeyboardInterrupt/SystemExit) still propagate.
                print("ERROR: internal error writing not-measured record "
                      "%s (%s: %s)" % (path, type(e).__name__, e),
                      file=sys.stderr)
                return EXIT_SETUP_ERROR
            print("NOT MEASURED: %s — %s (recorded in %s)"
                  % (endpoint, doc["reason"], path), file=sys.stderr)
            return EXIT_NOT_MEASURED

    total_completed = 0
    write_failed = False
    try:
        target = endpoint + "/v1/chat/completions"
        for profile in args.profile:
            levels_cfg = PROFILES[profile]
            deadline = time.monotonic() + MAX_PROFILE_SECONDS
            payloads = [build_payload(args.model, p, args.max_tokens)
                        for p in PROMPTS]
            doc = build_result_document(
                profile=profile, endpoint=endpoint, model=args.model,
                prompts=PROMPTS, max_tokens=args.max_tokens,
                timeout_s=args.timeout,
                requests_per_level=args.requests_per_level,
                auth_source=args.auth_source, health=health, levels=[],
                host=host_facts,
                provenance=("stub-self-test" if args.stub
                            else "live-endpoint"))
            path = os.path.join(
                out_dir, result_filename(profile=profile, endpoint=endpoint))
            for c in levels_cfg:
                level = run_level(target, payloads, args.headers, c,
                                  args.requests_per_level, deadline,
                                  args.timeout)
                doc["levels"].append(level)
                total_completed += level["completed"]
                # Recompute the derived totals from the levels written so
                # far (finding R3-final-doc-unproved): never frozen from the
                # empty build-time list.
                doc["totals"] = summarize_levels(doc["levels"])
                # Write each level's aggregate as it completes, atomically,
                # so a later write failure does not lose the levels already
                # done (finding R4-001).
                try:
                    write_results_atomic(path, doc)
                except OSError as e:
                    print("ERROR: cannot write results file %s: %s"
                          % (path, e), file=sys.stderr)
                    write_failed = True
                    break
                except Exception as e:
                    # Non-OSError (e.g. a serialization bug): classified and
                    # reported, never silently swallowed (advisory L9 item
                    # 4). The run stops exactly like a disk failure.
                    print("ERROR: internal error writing results file %s "
                          "(%s: %s) — harness error, not a disk failure"
                          % (path, type(e).__name__, e), file=sys.stderr)
                    write_failed = True
                    break
            if write_failed:
                # Stop the profile loop (finding R4-002): do not print a
                # success-shaped summary for a file that was not written,
                # and do not run the remaining profiles at full load.
                break
            print(render_table(doc))
            print("results: %s\n" % path)
    finally:
        if server is not None:
            server.shutdown()
            server.server_close()
    if write_failed:
        return EXIT_SETUP_ERROR
    if total_completed == 0:
        print("ALL REQUESTS FAILED: measured run completed 0 requests across "
              "profile(s) %s — see the results files for the error detail"
              % "+".join(args.profile), file=sys.stderr)
        return EXIT_ALL_FAILED
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())