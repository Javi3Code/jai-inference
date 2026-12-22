"""Local admission cap for one-shot decide runs (odd T1 / S1).

ADR 0002 axis-5 discipline for local engines: a conservative ceiling lives
in the provider module, durable state lives outside the repo, and refusal
happens BEFORE the engine is contacted. The state file
(``~/.local/share/jev-audio-decision/admission.json``, overridable with
``JEV_AUDIO_ADMISSION_STATE``) holds the held leases, each
``{pid, started_at, decision_id}``, and the durable refusal counter
``refused_total`` (odd T3) — no credentials, no audio content. The file is
``{"leases": [...], "refused_total": N}``; a legacy bare-list file (pre-T3)
loads with ``refused_total`` 0. Writes are atomic (temp file +
``os.replace``); stale leases are reclaimed lazily at acquire time (dead pid
on POSIX, or age beyond the TTL).
"""
import json
import os
import tempfile
import time
import uuid
from pathlib import Path

from . import pins

# Conservative default: one local one-shot run at a time (ADR 0002 axis 5).
DEFAULT_MAX_CONCURRENT = 1

# decide's wall-clock bound (cli.DEFAULT_TIMEOUT_S = 120 s) plus a 60 s
# grace: a lease older than this is stale even if its pid is still alive.
DEFAULT_LEASE_TTL_S = 180.0

STATE_FILENAME = "admission.json"
STATE_ENV_VAR = "JEV_AUDIO_ADMISSION_STATE"
CAP_ENV_VAR = "JEV_AUDIO_MAX_CONCURRENT"

# Process groups (os.killpg) exist on POSIX only; the same marker decides
# whether pid liveness can be probed with os.kill(pid, 0) (POSIX) or leases
# must be reclaimed by age alone (non-POSIX).
_POSIX = hasattr(os, "killpg")


class AdmissionRefused(Exception):
    """The concurrency cap is held: refuse BEFORE contacting the runtime."""

    def __init__(self, cap: int, active: int):
        super().__init__(
            f"concurrency cap {cap} held ({active} active lease(s))")
        self.cap = cap
        self.active = active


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
    """Read-only admission observability block (odd T3 / S1): the effective
    cap (flag/env/default), the number of live (non-stale) leases, and the
    durable refusal counter. Never mutates the state file."""
    leases, refused_total = _load(state_path())
    now = time.time()
    active = sum(1 for l in leases
                 if not _is_stale(l, now, DEFAULT_LEASE_TTL_S))
    cap = resolve_cap()
    if cap is None:
        cap = DEFAULT_MAX_CONCURRENT
    return {"cap": cap, "active": active, "refused_total": refused_total}


def acquire(max_concurrent: int = DEFAULT_MAX_CONCURRENT, *,
            state_file=None, ttl_s: float = DEFAULT_LEASE_TTL_S,
            now: float | None = None,
            decision_id: str | None = None) -> dict:
    """Take a lease, refusing (AdmissionRefused) when the cap is held.

    Lazy reclaim first: leases whose pid is dead (POSIX) or whose age
    exceeds ttl_s are dropped. The runtime must not be contacted until
    this returns. Every refusal increments the durable ``refused_total``
    counter, persisted atomically with the reclaimed lease list.
    """
    path = Path(state_file) if state_file is not None else state_path()
    now = time.time() if now is None else now
    decision_id = decision_id or uuid.uuid4().hex[:12]
    leases, refused_total = _load(path)
    kept = [l for l in leases if not _is_stale(l, now, ttl_s)]
    if len(kept) >= max_concurrent:
        # Refusal is a durable resource decision: persist the counter with
        # the (possibly reclaimed) lease list before raising.
        _save_atomic(path, kept, refused_total + 1)
        raise AdmissionRefused(max_concurrent, len(kept))
    lease = {"pid": os.getpid(), "started_at": now,
             "decision_id": decision_id}
    kept.append(lease)
    _save_atomic(path, kept, refused_total)
    return lease


def release(lease: dict, *, state_file=None) -> None:
    """Drop this run's lease (called in a finally path: a crash must not
    leak a lease beyond the TTL)."""
    path = Path(state_file) if state_file is not None else state_path()
    leases, refused_total = _load(path)
    kept = [l for l in leases
            if not (l.get("pid") == lease.get("pid")
                    and l.get("decision_id") == lease.get("decision_id"))]
    if len(kept) != len(leases):
        _save_atomic(path, kept, refused_total)