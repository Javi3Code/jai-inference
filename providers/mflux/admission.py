"""Self-contained one-shot admission lease for the mflux runtime adapter.

The admission declaration of the mflux profile (hooks `acquire`/`release`,
`max_concurrent: 1`) is implemented here with the SAME discipline as the
documented precedent `providers/jev-audio/jev_audio/admission.py`
(fc638c3 durable cap, 1e2b322 flock + run-bound TTL, 140cda1 refusal
counter):

- refusal BEFORE the runtime is contacted (the lease is taken first);
- durable state OUTSIDE the repository, no credentials, no image content;
- atomic writes (temp file + ``os.replace``) so readers never see a
  partial state file;
- the whole read→check→write lease cycle serialized by an inter-process
  ``flock`` on a sibling lock file, with a BOUNDED wait — a lock held
  elsewhere beyond ``LOCK_WAIT_S`` refuses with reason ``lock_timeout``
  instead of blocking forever;
- lazy stale-lease reclaim at acquire time: a lease is stale when its age
  exceeds ITS OWN effective TTL or (POSIX) its owner pid is dead; each
  stored lease is judged with its own stored ``ttl_s`` (a short-bound
  caller never reclaims a still-alive long-bound lease);
- durable refusal accounting that states EXACTLY which refusals the
  durable counters include: concurrency-cap refusals increment the
  state file's ``refused_total`` counter UNDER the lock; a
  lock-timeout refusal (which by definition runs WITHOUT the state
  lock) increments a DEDICATED bounded counter file
  (``<state>.locktimeouts``: ONE small JSON document, atomically
  replaced under its OWN separate lock, NEVER carrying leases and
  NEVER touching the state file) — so a timed-out waiter can never
  rewrite the lock holder's lease list and the counter is bounded in
  storage AND read cost; a ``state_error`` refusal is surfaced (named
  refusal + refusal receipt + stderr) but NOT durably counted — the OS
  failure that caused it is exactly why the state surface, and any
  counter in it, is unavailable — so no count is pretended;
  ``status()`` folds both counters into the reported ``refused_total``;
- OS failures creating/opening the state lock or writing the state
  surface as the named refusal ``state_error`` (``AdmissionRefused``),
  never a bare traceback, leaving no stale lease or state behind;
- a lease TTL DERIVED from the configured run bound when the caller
  supplies one (``timeout_s + LEASE_GRACE_S``) — a lease is never stale
  while its owner pid is alive and its age is within the TTL.

THE SEAM: the connection to jev-audio is this DOCUMENTED PRECEDENT, never
an import. The contract is language-neutral (each runtime adapter is
self-contained, no shared-code library), so jev-audio internals are
never imported here; the rules are mirrored, the code is independent.

State file: ``~/.local/share/mflux-oneshot/admission.json`` (overridable
with ``MFLUX_ADMISSION_STATE``), holding ``{"leases": [...],
"refused_total": N}`` where each lease is
``{pid, started_at, run_id, ttl_s}`` (``ttl_s`` is the effective TTL used
for staleness — per-lease observability). Writes are atomic; a missing or
corrupt file reads as ``(0 leases, 0)``. A lock-timeout refusal is
recorded in a SEPARATE, DEDICATED bounded counter file
(``<state>.locktimeouts``: a single small JSON document
``{"lock_timeout_refused_total": N}`` replaced atomically under its
own separate lock — bounded size and read cost, NEVER carrying leases,
NEVER touching the state file) so the lock holder's lease list is never
rewritten unlocked; its loader reads the document under a BOUNDED read
cap enforced BEFORE parsing — an oversized, corrupt, deeply-nested or
unreadable counter artifact fails CLOSED deterministically (count 0, a
bounded stderr warning, no uncaught exception) and the next recorded
refusal's atomic replace heals it; ``status()`` folds it into the
reported ``refused_total``.

Stdlib only — no new dependencies.
"""
import contextlib
import errno
import json
import math
import os
import sys
import tempfile
import time
import uuid
from pathlib import Path

try:
    import fcntl  # POSIX inter-process locking (the jev-audio 1e2b322 precedent)
except ImportError:  # non-POSIX: the state lock degrades to a no-op
    fcntl = None

# Conservative default: one local one-shot run at a time (the jev-audio
# DEFAULT_MAX_CONCURRENT precedent; the profile declares the same cap).
DEFAULT_MAX_CONCURRENT = 1

# Default run bound for the one-shot child (seconds): image generation is
# slow by nature (the registry's z-image-turbo job-1 took 35m22s), so the
# bound is generous but finite — the one-shot contract is start, run, exit,
# never an unbounded hang. The lease TTL is DERIVED from this bound plus
# the grace below (single source, no duplicated literal — the jev-audio
# TTL-drift lesson).
DEFAULT_RUN_BOUND_S = 3600.0

# Grace added to the configured run bound to derive the lease TTL: with a
# bound of ``timeout_s``, the lease TTL is ``timeout_s + LEASE_GRACE_S``,
# so a run inside its bound is never reclaimed while its pid is alive.
LEASE_GRACE_S = 60.0
DEFAULT_LEASE_TTL_S = DEFAULT_RUN_BOUND_S + LEASE_GRACE_S

STATE_ENV_VAR = "MFLUX_ADMISSION_STATE"
CAP_ENV_VAR = "MFLUX_MAX_CONCURRENT"

# Upper bound on the state-lock wait: a holder that never releases must
# not block every future run forever. After LOCK_WAIT_S the caller
# refuses with AdmissionRefused(reason="lock_timeout") and the runtime is
# never started.
LOCK_WAIT_S = 10.0
LOCK_POLL_S = 0.05

# Bound on any bounded admission stderr text — it covers BOTH uses
# (R2-002): the release-failure warning AND the ``state_error`` refusal
# detail (the AdmissionRefused message), plus the lock-timeout-counter
# recording warning: a pathological OSError message must not flood
# stderr — the same bounded-excerpt discipline the runner applies to
# CLI output in its receipt.
BOUNDED_ERROR_TEXT_LIMIT = 200

# Bound on the DEDICATED lock-timeout-counter lock wait: the counter
# has its OWN lock (never the state lock, never carried by leases), so
# the count never contends with the lease cycle; the increment is a
# short read→+1→atomic-replace cycle, so the wait is short and bounded
# — a counter lock contention or I/O failure warns (bounded) and never
# replaces the named lock_timeout refusal.
COUNTER_LOCK_WAIT_S = 1.0
COUNTER_LOCK_POLL_S = 0.02

# Bound on the DEDICATED lock-timeout-counter document READ (the R3-001
# / S14 load discipline): the counter is ONE small JSON document, so a
# generous small cap bounds the read BEFORE parsing — an oversized or
# corrupt external artifact fails CLOSED deterministically (count 0, a
# bounded warning) instead of an unbounded whole-file read, and a deeply
# nested document's RecursionError is caught, never propagated.
LOCK_TIMEOUT_COUNTER_MAX_BYTES = 4096

# Process groups / pid liveness probes exist on POSIX only; the same
# marker decides whether pid liveness can be probed with os.kill(pid, 0)
# (POSIX) or leases must be reclaimed by age alone (non-POSIX).
_POSIX = hasattr(os, "killpg")


def _bounded_error_text(exc: BaseException) -> str:
    """Bounded text for an exception's message: a pathological OSError
    message must not flood stderr (the same bounded-excerpt discipline
    the runner applies to CLI output in its receipt)."""
    text = str(exc) or type(exc).__name__
    if len(text) > BOUNDED_ERROR_TEXT_LIMIT:
        text = (text[:BOUNDED_ERROR_TEXT_LIMIT]
                + "... [truncated %d chars]"
                % (len(text) - BOUNDED_ERROR_TEXT_LIMIT))
    return text


class AdmissionRefused(Exception):
    """Refuse BEFORE contacting the runtime: the concurrency cap is held
    (reason ``"concurrency_cap"``), the state lock could not be acquired
    within ``LOCK_WAIT_S`` (reason ``"lock_timeout"``), or the admission
    state lock / state write failed with an OS error (reason
    ``"state_error"``)."""

    def __init__(self, cap, active, reason="concurrency_cap", cause=None):
        if reason == "lock_timeout":
            super().__init__(
                f"admission state lock held elsewhere beyond "
                f"{LOCK_WAIT_S:g}s")
        elif reason == "state_error":
            super().__init__(
                "admission state unavailable (%s)"
                % _bounded_error_text(cause))
        elif cap is None and active is None:
            # A refusal constructed without cap/active (e.g. an unknown
            # reason) must never print "None" — the jev-audio precedent.
            super().__init__(
                "concurrency cap held (active lease count unknown)")
        elif cap is None:
            super().__init__(
                f"concurrency cap held ({active} active lease(s))")
        elif active is None:
            super().__init__(
                f"concurrency cap {cap} held "
                f"(active lease count unknown)")
        else:
            super().__init__(
                f"concurrency cap {cap} held ({active} active lease(s))")
        self.cap = cap
        self.active = active
        self.reason = reason


def state_path() -> Path:
    """Durable admission state file (outside the repository)."""
    env = os.environ.get(STATE_ENV_VAR)
    if env:
        return Path(env)
    return (Path.home() / ".local" / "share" / "mflux-oneshot"
            / "admission.json")


def _pid_alive(pid: int) -> bool:
    """POSIX liveness probe; non-POSIX platforms fall back to age-only."""
    if not _POSIX:
        return True
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True  # exists, owned by someone else
    except OSError:
        return False
    return True


def _is_stale(lease: dict, now: float, ttl_s: float) -> bool:
    """A lease is stale when it outlived the TTL, or (POSIX) its pid died."""
    try:
        age = now - float(lease.get("started_at", 0))
    except (TypeError, ValueError):
        return True
    if age > ttl_s:
        return True
    return _POSIX and not _pid_alive(int(lease.get("pid", -1)))


def _effective_ttl(lease: dict) -> float:
    """The lease's OWN effective TTL for staleness: the stored ``ttl_s``
    field; a malformed entry falls back to ``DEFAULT_LEASE_TTL_S`` — the
    same fallback ``status()`` reports."""
    try:
        return float(lease.get("ttl_s", DEFAULT_LEASE_TTL_S))
    except (TypeError, ValueError):
        return DEFAULT_LEASE_TTL_S


def _valid_leases(raw) -> list:
    """Keep only well-formed lease entries; anything else is ignored."""
    if not isinstance(raw, list):
        return []
    return [e for e in raw
            if isinstance(e, dict)
            and isinstance(e.get("pid"), int)
            and isinstance(e.get("started_at"), (int, float))]


def _load(path: Path) -> tuple[list, int]:
    """Read ``(leases, refused_total)``; a missing or corrupt file reads
    as ``(0 leases, 0)``. A non-integer or negative counter reads as 0."""
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return [], 0
    if isinstance(doc, dict):
        refused = doc.get("refused_total")
        if (not isinstance(refused, int) or isinstance(refused, bool)
                or refused < 0):
            refused = 0
        return _valid_leases(doc.get("leases")), refused
    return [], 0


def _write_json_atomic(path: Path, doc) -> None:
    """Temp file + os.replace in the same directory: readers never see a
    partial file, and a failed write leaves no residue. The write is
    COMPLETE or raises: the buffered writer writes every byte of the
    record or fails — never a single ``os.write`` whose short-write
    count could be silently accepted (the R3-001 discipline)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=str(path.parent),
                               prefix=path.name + ".", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(doc, f, indent=2, ensure_ascii=False)
            f.write("\n")
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _save_atomic(path: Path, leases: list, refused_total: int) -> None:
    """Persist the admission state (leases + the concurrency-refusal
    counter) atomically — the same complete-write discipline as
    ``_write_json_atomic``."""
    _write_json_atomic(path,
                       {"leases": leases, "refused_total": refused_total})


@contextlib.contextmanager
def _state_lock(path: Path):
    """Inter-process lock guarding the read→check→write lease cycle.

    ``os.replace`` keeps the state file from ever being read partially,
    but it is not a transaction: without this lock two processes can both
    read the same lease list, both pass the cap check, and both write a
    lease. An exclusive ``flock`` on a sibling ``<state>.lock`` file
    serializes the whole read→check→write cycle. The wait is BOUNDED
    (LOCK_WAIT_S): a lock held elsewhere beyond the bound raises
    AdmissionRefused(reason="lock_timeout") instead of blocking forever.
    The lock is ADVISORY: the lock file is never cleaned up, and flock is
    not honoured across NFS (single-host semantics). On platforms without
    ``fcntl`` the lock degrades to a no-op (single-process semantics
    only)."""
    if fcntl is None:
        yield
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    lock_path = path.with_name(path.name + ".lock")
    fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
    try:
        deadline = time.monotonic() + LOCK_WAIT_S
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except OSError as exc:
                # Retry ONLY lock contention — flock LOCK_NB raises
                # BlockingIOError / EWOULDBLOCK while the lock is held.
                # Any other OSError is a real fault: re-raise it
                # immediately instead of burning the bounded wait and
                # mislabelling it a lock_timeout refusal.
                contention = (isinstance(exc, BlockingIOError)
                              or exc.errno in (errno.EWOULDBLOCK,
                                               errno.EAGAIN))
                if not contention:
                    raise
                if time.monotonic() >= deadline:
                    raise AdmissionRefused(None, None,
                                           reason="lock_timeout")
                time.sleep(LOCK_POLL_S)
        yield
    finally:
        os.close(fd)


def resolve_cap(explicit=None):
    """The effective admission cap: an explicit flag value, else the
    MFLUX_MAX_CONCURRENT env var, else the conservative default. None
    means invalid (the caller exits 2). Shared by the runner and any
    read-only view so the reported cap can never diverge."""
    cap = explicit
    if cap is None:
        env = os.environ.get(CAP_ENV_VAR)
        if env is not None:
            try:
                cap = int(env)
            except ValueError:
                return None
    if cap is None:
        cap = DEFAULT_MAX_CONCURRENT
    if not isinstance(cap, int) or isinstance(cap, bool) or cap < 1:
        return None
    return cap


def status() -> dict:
    """Read-only admission observability block: the effective cap, the
    number of live (non-stale) leases, the durable refusal counter, and
    the live lease records with their effective ``ttl_s``. Never mutates
    the state file. Staleness is judged with each lease's OWN effective
    ``ttl_s`` — the same per-lease rule ``acquire()``'s reclaim filter
    uses, so this block can never disagree with the cap check. The
    reported ``refused_total`` FOLDS both durable counters: the state
    file's (concurrency-cap refusals, written under the lock) plus the
    DEDICATED bounded lock-timeout counter (a single small document
    under its own lock, never carrying leases — bounded read cost)."""
    path = state_path()
    leases, refused_total = _load(path)
    now = time.time()
    live = [l for l in leases
            if not _is_stale(l, now, _effective_ttl(l))]
    cap = resolve_cap()
    if cap is None:
        cap = DEFAULT_MAX_CONCURRENT
    return {"cap": cap, "active": len(live),
            "refused_total": (refused_total
                              + _lock_timeout_refusal_count(path)),
            "leases": [{"pid": l["pid"], "started_at": l["started_at"],
                        "run_id": l.get("run_id"),
                        "ttl_s": l.get("ttl_s", DEFAULT_LEASE_TTL_S)}
                       for l in live]}


def acquire(max_concurrent=DEFAULT_MAX_CONCURRENT, *, state_file=None,
            ttl_s=DEFAULT_LEASE_TTL_S, timeout_s=None, now=None,
            run_id=None) -> dict:
    """Take a lease, refusing (AdmissionRefused) when the cap is held.

    Normative staleness rule (single source): a lease is stale when its
    age exceeds ``ttl_s`` OR its owner pid is dead (POSIX liveness
    probe); lazy reclaim drops exactly those leases before the cap check.
    The runtime must not be contacted until this returns. A
    concurrency-cap refusal increments the durable ``refused_total``
    counter, persisted atomically with the reclaimed lease list; a
    ``lock_timeout`` refusal increments the dedicated bounded
    lock-timeout counter (below); a ``state_error`` refusal is NOT
    durably counted — the state surface is unavailable, which IS the
    refusal — and surfaces only as the named refusal and its receipt.

    The whole read→check→write cycle runs under the inter-process state
    lock, so concurrent processes can never both pass the cap check; the
    lock wait is bounded (LOCK_WAIT_S) and a lock held elsewhere beyond
    the bound refuses with reason "lock_timeout".

    Run-bound TTL: when ``timeout_s`` (the configured run bound, e.g.
    ``--timeout``) is given, ``ttl_s`` is derived from it
    (``timeout_s + LEASE_GRACE_S``) instead of the fixed default. The
    derived ttl_s applies to the CALLER's own new lease only: lazy
    reclaim judges each STORED lease with its own stored ``ttl_s``, so a
    short-bound caller never reclaims a still-alive long-bound lease.
    ``timeout_s`` must be a finite positive number.

    Named failures, never a bare traceback: an OS failure creating or
    opening the state lock (or writing the state) surfaces as
    ``AdmissionRefused(reason="state_error")``, leaving no stale lease or
    state behind (every state write is atomic); a ``lock_timeout``
    refusal is durably counted in the DEDICATED bounded lock-timeout
    counter (``<state>.locktimeouts``: one small JSON document, atomic
    replace under its own separate lock — never the state file, never
    the leases list), folded into the reported ``refused_total``."""
    if timeout_s is not None:
        if not math.isfinite(timeout_s) or timeout_s <= 0:
            raise ValueError(
                "timeout_s must be a finite positive number of seconds")
        ttl_s = timeout_s + LEASE_GRACE_S
    path = Path(state_file) if state_file is not None else state_path()
    run_id = run_id or uuid.uuid4().hex[:12]
    try:
        with _state_lock(path):
            # Sample the clock INSIDE the lock: the age check must see the
            # same instant the lease list was read under the lock.
            now = time.time() if now is None else now
            leases, refused_total = _load(path)
            # Judge each stored lease's staleness with THAT lease's own
            # effective ttl_s — the caller-derived ttl_s belongs to the
            # caller's own new lease only.
            kept = [l for l in leases
                    if not _is_stale(l, now, _effective_ttl(l))]
            if len(kept) >= max_concurrent:
                # Refusal is a durable resource decision: persist the counter
                # with the (possibly reclaimed) lease list before raising.
                _save_atomic(path, kept, refused_total + 1)
                raise AdmissionRefused(max_concurrent, len(kept))
            lease = {"pid": os.getpid(), "started_at": now,
                     "run_id": run_id, "ttl_s": ttl_s}
            kept.append(lease)
            _save_atomic(path, kept, refused_total)
    except AdmissionRefused as exc:
        if exc.reason == "lock_timeout":
            # A lock-timeout refusal is durably counted — in the
            # DEDICATED bounded lock-timeout counter, under its OWN
            # separate lock: the state lock could not be acquired, and
            # the state file and its leases list are NEVER touched
            # unlocked (the reviewed race). Best-effort: a counter I/O
            # failure warns (bounded) and never replaces the refusal.
            _record_lock_timeout_refusal(path)
        raise
    except OSError as exc:
        # An OS failure creating/opening the state lock (or writing the
        # state): the NAMED admission refusal ``state_error`` — never a
        # bare traceback — and no stale lease or state is left behind:
        # every state write here is atomic, so a failed write leaves the
        # previous state untouched and no new lease exists.
        raise AdmissionRefused(None, None, reason="state_error",
                               cause=exc) from exc
    return lease


class _CounterLockTimeout(Exception):
    """Internal signal: the DEDICATED lock-timeout-counter lock was held
    beyond the bounded counter wait — the count is NOT recorded, and the
    loss is surfaced as a bounded stderr warning, never silent (the
    R3-001 discipline: a count is never silently lost)."""


def _lock_timeout_counter_path(path: Path) -> Path:
    """The durable lock-timeout refusal counter: a SEPARATE, DEDICATED
    bounded counter file (``<state>.locktimeouts``) holding ONE small
    JSON document — NEVER leases, NEVER the state file's content — so a
    timed-out waiter can never rewrite the lock holder's lease list
    (the reviewed race, R2-001 / R4-LockTimeoutCounterRace) and the
    counter is bounded in storage AND read cost (R3-002 /
    R4-LockTimeoutCounterLoad)."""
    return path.with_name(path.name + ".locktimeouts")


@contextlib.contextmanager
def _counter_lock(counter: Path):
    """The DEDICATED inter-process lock guarding the lock-timeout
    counter's read→+1→atomic-replace cycle — a SEPARATE lock file
    (``<counter>.lock``), NEVER the state lock, so the counter
    accounting can never contend with or clobber the lease cycle. The
    wait is bounded (COUNTER_LOCK_WAIT_S): contention beyond the bound
    raises ``_CounterLockTimeout`` (the count is then NOT recorded —
    warned, never silent). Like the state lock this is ADVISORY
    (single-host flock semantics); on platforms without ``fcntl`` it
    degrades to a no-op (single-process semantics only)."""
    if fcntl is None:
        yield
        return
    counter.parent.mkdir(parents=True, exist_ok=True)
    lock_path = counter.with_name(counter.name + ".lock")
    fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
    try:
        deadline = time.monotonic() + COUNTER_LOCK_WAIT_S
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except OSError as exc:
                # Retry ONLY lock contention — flock LOCK_NB raises
                # BlockingIOError / EWOULDBLOCK while the lock is held.
                # Any other OSError is a real fault: re-raise it (the
                # caller warns, bounded).
                contention = (isinstance(exc, BlockingIOError)
                              or exc.errno in (errno.EWOULDBLOCK,
                                               errno.EAGAIN))
                if not contention:
                    raise
                if time.monotonic() >= deadline:
                    raise _CounterLockTimeout()
                time.sleep(COUNTER_LOCK_POLL_S)
        yield
    finally:
        os.close(fd)


def _read_counter_bounded(path: Path) -> str:
    """Read AT MOST ``LOCK_TIMEOUT_COUNTER_MAX_BYTES`` BYTES (plus a
    one-byte probe) from ``path`` and decode it as UTF-8: the size cap
    is enforced BEFORE parsing, mirroring the local preset's bounded-read
    discipline (``scripts/local-install-preset.py`` ``read_bounded``,
    R3-001) — an oversized external artifact never grows the read past
    the cap (bounded memory AND time). Total: an oversized or unreadable
    path raises OSError (and undecodable content ValueError); the caller
    fails CLOSED — the read itself never propagates an uncaught
    exception."""
    with open(str(path), "rb") as handle:
        data = handle.read(LOCK_TIMEOUT_COUNTER_MAX_BYTES + 1)
    if len(data) > LOCK_TIMEOUT_COUNTER_MAX_BYTES:
        raise OSError("counter document exceeds the %d-byte read cap"
                      % LOCK_TIMEOUT_COUNTER_MAX_BYTES)
    return data.decode("utf-8")


def _warn_counter_untrusted(counter: Path, exc: BaseException) -> None:
    """Surface an untrusted lock-timeout counter document (oversized,
    unreadable, undecodable, malformed, or too deeply nested to parse)
    as a bounded stderr warning: the count FAILS CLOSED to 0 — never an
    unbounded whole-file read, never an uncaught exception — and the
    next recorded refusal's COMPLETE atomic replace heals the document
    (bounded storage restored)."""
    sys.stderr.write(
        "mflux: warning: the lock-timeout refusal counter could not be "
        "trusted (the count fails closed to 0; the next recorded refusal "
        "rewrites the document): %s\n"
        % _bounded_error_text(exc))


def _load_lock_timeout_count(counter: Path) -> int:
    """Read the bounded counter document; a MISSING file reads as 0.
    An EXISTING document that is oversized, unreadable, undecodable,
    malformed, or too deeply nested to parse FAILS CLOSED
    deterministically (R3-001 / S14): the count is 0 — the read cap is
    enforced BEFORE parsing (never an unbounded whole-file read) and a
    RecursionError from the parser is caught (never an uncaught
    exception) — with a bounded stderr warning (never silent). Because
    every write is a COMPLETE atomic replace (``_write_json_atomic``),
    the next recorded refusal rewrites the document completely: an
    oversized or corrupt artifact is healed (bounded storage restored)
    and a torn record can never occur or accumulate."""
    try:
        data = _read_counter_bounded(counter)
    except FileNotFoundError:
        return 0
    except (OSError, ValueError) as exc:
        _warn_counter_untrusted(counter, exc)
        return 0
    try:
        doc = json.loads(data)
    except (ValueError, RecursionError) as exc:
        _warn_counter_untrusted(counter, exc)
        return 0
    if isinstance(doc, dict):
        count = doc.get("lock_timeout_refused_total")
        if (isinstance(count, int) and not isinstance(count, bool)
                and count >= 0):
            return count
    _warn_counter_untrusted(counter, ValueError("not a counter document"))
    return 0


def _record_lock_timeout_refusal(path: Path) -> None:
    """Record a ``lock_timeout`` refusal in the durable counter WITHOUT
    the state lock and WITHOUT ever rewriting the state file: the
    increment is a read→+1→COMPLETE-atomic-replace of the SINGLE small
    counter document (``<state>.locktimeouts``), serialized by its OWN
    dedicated lock — never leases, never the state file, so a timed-out
    waiter can never clobber the lock holder's saved lease list and
    concurrent recorders can never lose an update. The write is COMPLETE
    or raises (no short-write is silently accepted, R3-001); a counter
    lock contention or I/O failure is best-effort like the release
    path: it surfaces as a bounded stderr warning and never replaces the
    named refusal — the count is never silently lost."""
    counter = _lock_timeout_counter_path(path)
    try:
        with _counter_lock(counter):
            count = _load_lock_timeout_count(counter)
            _write_json_atomic(counter,
                               {"lock_timeout_refused_total": count + 1})
    except _CounterLockTimeout:
        sys.stderr.write(
            "mflux: warning: could not record the admission refusal "
            "(best-effort): the refusal counter lock was held beyond "
            "%gs\n" % COUNTER_LOCK_WAIT_S)
    except OSError as exc:
        sys.stderr.write(
            "mflux: warning: could not record the admission refusal "
            "(best-effort): %s\n" % _bounded_error_text(exc))


def _lock_timeout_refusal_count(path: Path) -> int:
    """The durable lock-timeout refusal count folded into ``status()``'s
    reported ``refused_total``: the counter document is a SINGLE small
    JSON object, so the read is bounded no matter how many refusals
    were recorded (R3-002 / R4-LockTimeoutCounterLoad) — and the read
    itself is capped BEFORE parsing (the R3-001 / S14 load discipline):
    an oversized, unreadable, malformed or too-deeply-nested document
    fails CLOSED to 0 with a bounded stderr warning, never an unbounded
    whole-file read and never an uncaught exception. A missing document
    counts 0."""
    return _load_lock_timeout_count(_lock_timeout_counter_path(path))


def _warn_release_failure(exc: BaseException) -> None:
    """Surface a release I/O failure as a BOUNDED stderr warning:
    release() runs from the runner's finally path, so a lock
    or state-write failure must neither raise nor be silent — the run's
    outcome stands, and the lease the release could not drop is
    reclaimed lazily by the TTL / dead-pid rules at the next acquire.
    The warning text is bounded like the runner's receipt excerpts: a
    pathological OSError message must not flood stderr."""
    sys.stderr.write(
        "mflux: warning: admission lease release failed (best-effort; "
        "the lease is reclaimed lazily at the next acquire): %s\n"
        % _bounded_error_text(exc))


def release(lease: dict, *, state_file=None) -> None:
    """Drop this run's lease (called in a finally path: a crash must not
    leak a lease beyond the TTL). Runs under the inter-process state
    lock: the read→filter→write cycle is a transaction.

    Best-effort cleanup: NO failure here may ever change the
    run's outcome or propagate out of the finally path — a lock timeout
    gives up silently, and an OSError (a lock I/O or state-write failure)
    surfaces only as a bounded stderr warning via
    ``_warn_release_failure``. A lease the release could not drop is
    reclaimed lazily by the TTL / dead-pid rules at the next acquire."""
    path = Path(state_file) if state_file is not None else state_path()
    try:
        with _state_lock(path):
            leases, refused_total = _load(path)
            kept = [l for l in leases
                    if not (l.get("pid") == lease.get("pid")
                            and l.get("run_id") == lease.get("run_id"))]
            if len(kept) != len(leases):
                _save_atomic(path, kept, refused_total)
    except AdmissionRefused:
        # Lock held elsewhere beyond LOCK_WAIT_S: best-effort cleanup
        # gives up silently; the lease is reclaimed lazily at the next
        # acquire.
        pass
    except OSError as exc:
        # A lock or state-write I/O failure here must never turn
        # a completed run into an uncaught exception nor replace a named
        # failure: best-effort gives up and warns (bounded) on stderr.
        _warn_release_failure(exc)