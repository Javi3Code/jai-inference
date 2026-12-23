"""Local admission cap for one-shot decide runs (fc638c3).

ADR 0002 axis-5 discipline for local engines: a conservative ceiling lives
in the provider module, durable state lives outside the repo, and refusal
happens BEFORE the engine is contacted. The state file
(``~/.local/share/jev-audio-decision/admission.json``, overridable with
``JEV_AUDIO_ADMISSION_STATE``) holds the held leases, each
``{pid, started_at, decision_id, ttl_s}`` (``ttl_s`` is the effective TTL
used for staleness — per-lease observability), and the durable
refusal counter ``refused_total`` (140cda1) — no credentials, no audio
content. The read-only observability block (``status()``, embedded in
doctor/capabilities) additionally reports the live lease records with
their effective ``ttl_s`` (per-lease TTL observability). The file is
``{"leases": [...], "refused_total": N}``; a legacy
bare-list file (pre-counter) loads with ``refused_total`` 0. Writes are
atomic (temp file + ``os.replace``); stale leases are reclaimed lazily at
acquire time (dead pid on POSIX, or age beyond the TTL). Atomicity is not a
transaction: the whole read→check→write lease cycle is serialized by an
inter-process ``flock`` on a lock file next to the state file (1e2b322),
with a BOUNDED wait — a lock held elsewhere beyond ``LOCK_WAIT_S`` refuses
with ``AdmissionRefused(reason="lock_timeout")`` instead of blocking
forever. The lease TTL is derived from the configured run bound when the
caller supplies one (1e2b322): a lease is never stale while its owner pid
is alive and its age is within the TTL (derived from the run bound when
supplied).
"""
import contextlib
import errno
import json
import math
import os
import tempfile
import time
import uuid
from pathlib import Path

from . import pins, profiles

try:
    import fcntl  # POSIX inter-process locking (1e2b322)
except ImportError:  # non-POSIX: the state lock degrades to a no-op
    fcntl = None

# Conservative default: one local one-shot run at a time (ADR 0002 axis 5).
DEFAULT_MAX_CONCURRENT = 1

# Grace added to the configured run bound to derive the lease TTL (1e2b322):
# with a bound of ``timeout_s``, the lease TTL is ``timeout_s +
# LEASE_GRACE_S``, so a run inside its bound is never reclaimed while its
# pid is alive. DEFAULT_LEASE_TTL_S is DERIVED from the default run bound —
# the default profile's bound, the same source cli.DEFAULT_TIMEOUT_S aliases
# — plus this grace: one source, no duplicated literal (R2-TTL-DRIFT). It
# stays the default for callers that pass no bound.
LEASE_GRACE_S = 60.0
DEFAULT_LEASE_TTL_S = (
    profiles.DEFAULT_PROFILE.default_timeout_s + LEASE_GRACE_S)

STATE_FILENAME = "admission.json"
STATE_ENV_VAR = "JEV_AUDIO_ADMISSION_STATE"
CAP_ENV_VAR = "JEV_AUDIO_MAX_CONCURRENT"

# Upper bound on the state-lock wait: a holder that never releases must not
# block every future decide forever. After LOCK_WAIT_S the caller refuses
# with AdmissionRefused(reason="lock_timeout") and the runtime is never
# started (exit-5 refusal-receipt path in the CLI).
LOCK_WAIT_S = 10.0
LOCK_POLL_S = 0.05

# Process groups (os.killpg) exist on POSIX only; the same marker decides
# whether pid liveness can be probed with os.kill(pid, 0) (POSIX) or leases
# must be reclaimed by age alone (non-POSIX).
_POSIX = hasattr(os, "killpg")


class AdmissionRefused(Exception):
    """Refuse BEFORE contacting the runtime: either the concurrency cap is
    held (reason ``"concurrency_cap"``) or the state lock could not be
    acquired within ``LOCK_WAIT_S`` (reason ``"lock_timeout"``)."""

    def __init__(self, cap: int | None, active: int | None,
                 reason: str = "concurrency_cap"):
        if reason == "lock_timeout":
            super().__init__(
                f"admission state lock held elsewhere beyond "
                f"{LOCK_WAIT_S:g}s")
        elif cap is None and active is None:
            # R2-admission-refused-cap-optional-misleading: a refusal
            # constructed without cap/active (e.g. an unknown reason) must
            # never print "None"; the normal-path text below stays
            # byte-identical for callers that supply both.
            super().__init__(
                "concurrency cap held (active lease count unknown)")
        elif cap is None:
            # R3-mixed-none-message-loses-value: keep the value that IS
            # known (active) instead of collapsing to the guarded string.
            super().__init__(
                f"concurrency cap held ({active} active lease(s))")
        elif active is None:
            # R3-mixed-none-message-loses-value: keep the value that IS
            # known (cap) instead of collapsing to the guarded string.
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
    """Durable admission state file (outside the repo)."""
    env = os.environ.get(STATE_ENV_VAR)
    if env:
        return Path(env)
    return pins.VENV_DIR.parent / STATE_FILENAME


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
    field; a legacy lease without one (or a malformed entry) falls back to
    ``DEFAULT_LEASE_TTL_S`` — the same fallback ``status()`` reports."""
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
    """Read ``(leases, refused_total)``; a missing or corrupt file reads as
    ``(0 leases, 0)``. Backward compatible: a legacy bare-list state file
    (pre-T3) loads with ``refused_total`` 0; a non-integer or negative
    counter also reads as 0."""
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return [], 0
    if isinstance(doc, list):
        return _valid_leases(doc), 0
    if isinstance(doc, dict):
        refused = doc.get("refused_total")
        if (not isinstance(refused, int) or isinstance(refused, bool)
                or refused < 0):
            refused = 0
        return _valid_leases(doc.get("leases")), refused
    return [], 0


def _save_atomic(path: Path, leases: list, refused_total: int) -> None:
    """Temp file + os.replace in the same directory: readers never see a
    partial state file, and a failed write leaves no residue."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=str(path.parent),
                               prefix=path.name + ".", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump({"leases": leases, "refused_total": refused_total},
                      f, indent=2, ensure_ascii=False)
            f.write("\n")
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


@contextlib.contextmanager
def _state_lock(path: Path):
    """Inter-process lock guarding the read→check→write lease cycle
    (1e2b322).

    ``os.replace`` keeps the state file from ever being read partially,
    but it is not a transaction: without this lock two processes can both
    read the same lease list, both pass the cap check, and both write a
    lease. An exclusive ``flock`` on a sibling ``<state>.lock`` file
    (e.g. ``admission.json.lock``) serializes the whole read→check→write
    cycle. The wait is BOUNDED (LOCK_WAIT_S): a lock held elsewhere beyond
    the bound raises AdmissionRefused(reason="lock_timeout") instead of
    blocking forever. The lock is ADVISORY: the lock file is never cleaned
    up, and flock is not honoured across NFS (single-host semantics). On
    platforms without ``fcntl`` the lock degrades to a no-op (single-
    process semantics only).
    """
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
                # R2-lock-wait-broad-oserror-mislabel: retry ONLY lock
                # contention — flock LOCK_NB raises BlockingIOError /
                # EWOULDBLOCK while the lock is held. Any other OSError
                # (bad descriptor, etc.) is a real fault: re-raise it
                # immediately with its real cause instead of burning the
                # bounded wait and mislabelling it a lock_timeout refusal.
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


def resolve_cap(explicit: int | None = None) -> int | None:
    """The effective admission cap: an explicit flag value, else the
    JEV_AUDIO_MAX_CONCURRENT env var, else the conservative default.
    None means invalid (the caller exits 2).

    Shared by decide (via the CLI flag) and the read-only doctor /
    capabilities views so the reported cap can never diverge.
    """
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
    """Read-only admission observability block (140cda1): the effective
    cap (flag/env/default), the number of live (non-stale) leases, the
    durable refusal counter, and the live lease records with their
    effective ``ttl_s`` (per-lease TTL observability, additive: existing
    keys unchanged). Never mutates the state file. Staleness is judged
    with each lease's OWN effective ``ttl_s`` — the stored value, with a
    legacy/malformed entry falling back to ``DEFAULT_LEASE_TTL_S`` — the
    same per-lease rule ``acquire()``'s reclaim filter uses, so this block
    can never disagree with the cap check. Each lease record carries its
    own effective ``ttl_s`` in the state file; a legacy lease without one
    reports ``DEFAULT_LEASE_TTL_S``."""
    leases, refused_total = _load(state_path())
    now = time.time()
    live = [l for l in leases
            if not _is_stale(l, now, _effective_ttl(l))]
    active = len(live)
    cap = resolve_cap()
    if cap is None:
        cap = DEFAULT_MAX_CONCURRENT
    return {"cap": cap, "active": active, "refused_total": refused_total,
            "leases": [{"pid": l["pid"], "started_at": l["started_at"],
                        "decision_id": l.get("decision_id"),
                        "ttl_s": l.get("ttl_s", DEFAULT_LEASE_TTL_S)}
                       for l in live]}


def acquire(max_concurrent: int = DEFAULT_MAX_CONCURRENT, *,
            state_file=None, ttl_s: float = DEFAULT_LEASE_TTL_S,
            timeout_s: float | None = None,
            now: float | None = None,
            decision_id: str | None = None) -> dict:
    """Take a lease, refusing (AdmissionRefused) when the cap is held.

    Normative staleness rule (single source): a lease is stale when its
    age exceeds ``ttl_s`` OR its owner pid is dead (POSIX liveness probe);
    lazy reclaim drops exactly those leases before the cap check. The
    runtime must not be contacted until this returns. Every refusal
    increments the durable ``refused_total`` counter, persisted atomically
    with the reclaimed lease list.

    The whole read→check→write cycle runs under the inter-process state
    lock (1e2b322), so concurrent processes can never both pass the
    cap check; the lock wait is bounded (LOCK_WAIT_S) and a lock held
    elsewhere beyond the bound refuses with reason "lock_timeout".

    Run-bound TTL (1e2b322): when ``timeout_s`` (the configured run bound, e.g.
    ``--timeout``) is given, ``ttl_s`` is derived from it
    (``timeout_s + LEASE_GRACE_S``) instead of the fixed default. The
    liveness guarantee: a lease is never stale while its owner pid is
    alive AND its age is <= ``ttl_s`` — with a run bound supplied, that
    covers the whole bound plus grace. ``timeout_s`` must be a finite
    positive number. The derived ttl_s applies to the CALLER's own new
    lease only: lazy reclaim judges each STORED lease with its own stored
    ``ttl_s`` (legacy leases fall back to ``DEFAULT_LEASE_TTL_S``), so a
    short-bound caller never reclaims a still-alive long-bound lease
    (R4-derived-ttl-reclaim-cap-violation).
    """
    if timeout_s is not None:
        if not math.isfinite(timeout_s) or timeout_s <= 0:
            raise ValueError(
                "timeout_s must be a finite positive number of seconds")
        ttl_s = timeout_s + LEASE_GRACE_S
    path = Path(state_file) if state_file is not None else state_path()
    decision_id = decision_id or uuid.uuid4().hex[:12]
    with _state_lock(path):
        # Sample the clock INSIDE the lock (R3-lease-now-captured-before-
        # state-lock): the age check must see the same instant the lease
        # list was read under the lock.
        now = time.time() if now is None else now
        leases, refused_total = _load(path)
        # Judge each stored lease's staleness with THAT lease's own
        # effective ttl_s (R4-derived-ttl-reclaim-cap-violation): the
        # caller-derived ttl_s belongs to the caller's own new lease, and
        # using it for every stored lease would let a short-bound run
        # reclaim a still-alive long-bound run's lease, violating the cap.
        kept = [l for l in leases
                if not _is_stale(l, now, _effective_ttl(l))]
        if len(kept) >= max_concurrent:
            # Refusal is a durable resource decision: persist the counter
            # with the (possibly reclaimed) lease list before raising.
            _save_atomic(path, kept, refused_total + 1)
            raise AdmissionRefused(max_concurrent, len(kept))
        lease = {"pid": os.getpid(), "started_at": now,
                 "decision_id": decision_id, "ttl_s": ttl_s}
        kept.append(lease)
        _save_atomic(path, kept, refused_total)
    return lease


def release(lease: dict, *, state_file=None) -> None:
    """Drop this run's lease (called in a finally path: a crash must not
    leak a lease beyond the TTL). Runs under the inter-process state lock
    (1e2b322): the read→filter→write cycle is a transaction.

    Best-effort cleanup (R3-release-lock-timeout-new-exception): a lock
    timeout here must never raise — release() runs from a finally path and
    must not mask the run's outcome. The typed lock_timeout refusal stays
    acquire-only semantics; a lease the release could not drop is reclaimed
    lazily by the TTL / dead-pid rules at the next acquire."""
    path = Path(state_file) if state_file is not None else state_path()
    try:
        with _state_lock(path):
            leases, refused_total = _load(path)
            kept = [l for l in leases
                    if not (l.get("pid") == lease.get("pid")
                            and l.get("decision_id") == lease.get("decision_id"))]
            if len(kept) != len(leases):
                _save_atomic(path, kept, refused_total)
    except AdmissionRefused:
        # Lock held elsewhere beyond LOCK_WAIT_S: best-effort cleanup gives
        # up silently; the lease is reclaimed lazily at the next acquire.
        pass