"""Request budget for benchmark runs: pace remote calls, never hide a throttle.

Why this module exists. A full run of this harness fires several hundred HTTP
requests at one shared endpoint, which enforces a rate limit per API key that is
*shared with everything else the account is doing* and answers ``429 Too Many
Requests`` when it is exceeded. Repeating whole A/B runs therefore throttled the
owner's own work, and -- worse for a measurement instrument -- the runs kept
going and produced degraded rows that look like numbers. A benchmark must not be
a denial of service against the person running it.

So four things, and nothing else:

* **Pace.** ``TokenBucket`` spaces remote HTTP calls so a run stays below the
  configured rate. ``DEFAULT_RPM`` is deliberately well below the documented cap
  because the machine shares the account with a human.
* **Bypass loopback.** A local endpoint has no shared budget, and delaying it
  would distort the latency this harness exists to measure. Detection is by URL
  *host* only (no product names, no DNS resolution).
* **Count.** Every request is counted per capability (``embed`` / ``rerank``) and
  per arm, so the runner can price a run before it starts and report what it
  actually cost afterwards.
* **Stop on a throttle.** The first ``429`` halts the run: every later request
  raises ``RequestThrottled`` without being sent, so counting a violation never
  means continuing to commit it. Continuing is a flag, not a default.

Nothing here sleeps in tests: the clock and the sleep function are injected.
"""

from __future__ import annotations

import ipaddress
import os
import time
from typing import Any, Callable, Dict, Optional
from urllib.parse import urlsplit

# The documented cap is 60 requests/minute per API key, shared with everything
# else the account is doing. This was 20 and a real run still collected 23 x 429
# (the rest of the account was using the budget too), so the default is now a
# sixth of the cap: the run leaves ~50 requests/minute to the human and takes the
# slow lane. A rate that only looks safe is what produced the incident.
DEFAULT_RPM = 10

# Read by the bench only (the provider never looks at it), named like the other
# benchmark-only knobs this harness already resolves.
RPM_ENV_VAR = "NAN_BENCH_RPM"

# How long a run may be expected to take before it needs an explicit yes. The
# full six-arm ablation at the default rate estimates ~30 minutes, so this window
# lets the published recipe run unflagged and still catches a surprise -- a lower
# rate, more arms, a bigger corpus -- before it spends an hour.
DEFAULT_MAX_RUN_MINUTES = 45.0

# Read by the bench only, like RPM_ENV_VAR.
MAX_MINUTES_ENV_VAR = "NAN_BENCH_MAX_MINUTES"


def endpoint_host(url: str) -> str:
    """The host of *url*, lowercased, or ``""`` when it has none.

    Deliberately no DNS: a name that resolves to loopback is not detected as
    one, because resolution would make pacing depend on the network.
    """
    try:
        return (urlsplit(url).hostname or "").lower()
    except ValueError:
        return ""


def is_loopback_endpoint(url: str) -> bool:
    """Whether *url* points at this machine, by host only.

    Loopback is ``localhost``, the ``localhost`` namespace, and anything the
    standard library classifies as a loopback address (``127.0.0.0/8``, ``::1``).
    Host only, so ``http://127.0.0.1.nan.builders/v1`` is remote -- a prefix
    match on the string would have called it local and left a real endpoint
    unpaced.
    """
    host = endpoint_host(url)
    if not host:
        return False
    if host == "localhost" or host.endswith(".localhost"):
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


class RequestThrottled(RuntimeError):
    """A request that was *not* sent, because the run already saw a 429.

    Raised instead of returning so a halted run cannot look like a slow one: the
    call sites see an error, the run stops, and no further HTTP request is made.
    """


class NullBucket:
    """No pacing at all: ``--rpm 0``, and loopback traffic that bypasses pacing."""

    def take(self) -> float:
        return 0.0


class TokenBucket:
    """A token bucket with an injectable clock, so tests never sleep.

    ``rpm`` tokens are added per minute up to ``burst``, and every call spends
    one. A call that finds none waits exactly long enough for one to appear and
    reports how long it waited. ``burst=1`` (the default) means strictly one
    request per ``60/rpm`` seconds, with no free traffic: the run's rate is the
    ceiling, not an average it may exceed in a window.
    """

    def __init__(
        self,
        rpm: float,
        burst: int = 1,
        clock: Callable[[], float] = time.monotonic,
        sleep: Optional[Callable[[float], None]] = time.sleep,
    ):
        if rpm <= 0:
            raise ValueError(f"rpm must be positive, got {rpm!r}")
        self.rpm = rpm
        self.rate_per_second = rpm / 60.0
        self.capacity = max(1, int(burst))
        self._clock = clock
        self._sleep = sleep
        self._tokens = float(self.capacity)
        self._updated = clock()

    def take(self) -> float:
        """Spend one token, waiting if necessary. Returns the seconds waited."""
        now = self._clock()
        if now > self._updated:
            refilled = (now - self._updated) * self.rate_per_second
            self._tokens = min(float(self.capacity), self._tokens + refilled)
            self._updated = now

        if self._tokens >= 1.0:
            self._tokens -= 1.0
            return 0.0

        wait = (1.0 - self._tokens) / self.rate_per_second
        if self._sleep is not None:
            self._sleep(wait)
        self._tokens = 0.0
        # Advance the schedule by the wait we just served, so a virtual clock
        # that does not move with sleep still produces the same pacing.
        self._updated += wait
        return wait


def make_bucket(
    rpm: float,
    *,
    clock: Callable[[], float] = time.monotonic,
    sleep: Optional[Callable[[float], None]] = time.sleep,
) -> Any:
    """The bucket for *rpm*: a real token bucket, or none when pacing is off."""
    if rpm <= 0:
        return NullBucket()
    return TokenBucket(rpm, clock=clock, sleep=sleep)


class RequestBudget:
    """This run's shared rate, plus one provider's throttle counts.

    One budget object per provider (so a ``429`` lands on the arm that caused
    it) but one *bucket* per run, injected: the remote limit belongs to the API
    key, not to an arm, so separate buckets would multiply the budget by the
    number of arms.
    """

    def __init__(
        self,
        rpm: Optional[float] = None,
        *,
        bucket: Any = None,
        continue_on_throttle: bool = False,
    ):
        self.rpm = DEFAULT_RPM if rpm is None else rpm
        self.bucket = bucket if bucket is not None else make_bucket(self.rpm)
        # Off by default: a 429 ends the run. Only an explicit flag lets a run
        # keep spending a budget the remote has already refused.
        self.continue_on_throttle = continue_on_throttle
        self.throttles: Dict[str, int] = {}
        # Every HTTP request this arm made, and how many of them were paced.
        # ``embed`` and ``rerank`` are counted apart because the reranker is one
        # call per query and that is the count that decides whether a run fits.
        self.requests: Dict[str, int] = {}
        self.paced_requests: Dict[str, int] = {}

    def take(self) -> float:
        return self.bucket.take()

    def note_request(self, capability: str, paced: bool = False) -> None:
        self.requests[capability] = self.requests.get(capability, 0) + 1
        if paced:
            self.paced_requests[capability] = self.paced_requests.get(capability, 0) + 1

    def note_throttle(self, capability: str) -> None:
        self.throttles[capability] = self.throttles.get(capability, 0) + 1

    @property
    def total(self) -> int:
        return sum(self.throttles.values())

    @property
    def halted(self) -> bool:
        """Whether this arm must stop sending because a 429 was seen."""
        return bool(self.throttles) and not self.continue_on_throttle

    @property
    def request_total(self) -> int:
        return sum(self.requests.values())

    @property
    def paced_total(self) -> int:
        return sum(self.paced_requests.values())


def resolve_rpm(args: Any) -> int:
    """The rate for this run: ``--rpm``, then ``NAN_BENCH_RPM``, then the default.

    Zero disables pacing and is the only explicit way to do it: the default is
    the point of this module, and an accidental zero (an empty variable, a typo)
    must not turn the bench back into a flood.
    """
    return _resolve_number(
        args,
        "rpm",
        RPM_ENV_VAR,
        DEFAULT_RPM,
        "an integer number of requests per minute",
        integer=True,
    )


def resolve_max_minutes(args: Any) -> float:
    """The budget window: ``--max-minutes``, then ``NAN_BENCH_MAX_MINUTES``."""
    return _resolve_number(
        args,
        "max_minutes",
        MAX_MINUTES_ENV_VAR,
        DEFAULT_MAX_RUN_MINUTES,
        "a number of minutes",
        integer=False,
    )


def _resolve_number(args, attribute, env_var, default, what, *, integer):
    raw = getattr(args, attribute, None)
    source = f"--{attribute.replace('_', '-')}"
    if raw is None:
        raw = os.environ.get(env_var)
        source = env_var
    if raw is None or raw == "":
        return default
    try:
        value = int(raw) if integer else float(raw)
    except (TypeError, ValueError):
        raise SystemExit(f"error: {source}={raw!r} is not {what}") from None
    if value < 0:
        raise SystemExit(f"error: {source}={value} is negative")
    return value
