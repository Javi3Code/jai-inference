# jai-inference-rate-limiter-adapter

Slot-based concurrency control with lazy TTL reclamation and an exact
sliding-window requests-per-minute limiter, for AI inference providers. Zero
external dependencies: `std::sync` and `std::time` only.

Acquire a `Slot`, hold it during the request, drop it when done. A lease older
than `slot_ttl` is a zombie: it is reclaimed lazily on acquire (or by
`reclaim()`) so the pool never starves, and the pool never exceeds
`max_concurrent` in enforced mode. A long-running request renews its lease with
`Slot::extend`. RPM limiting is optional and composed with concurrency: a request
needs both free capacity and rate budget. The RPM budget is **weighted** (R2):
`max_requests_per_minute` is a budget of units per window, every grant records
`(Instant, weight)`, and a grant of cost `c` is admitted only while the summed
live weights plus `c` fit the limit.

## Contents

- [Use it](#use-it)
- [Priority classes (R8)](#priority-classes-r8)
- [Adaptive concurrency limit (R9)](#adaptive-concurrency-limit-r9)
- [Keyed rate limiting (R1)](#keyed-rate-limiting-r1)
- [Errors a caller must handle](#errors-a-caller-must-handle)
- [Behaviors worth knowing](#behaviors-worth-knowing)
- [Thread budget and benchmarks](#thread-budget-and-benchmarks)
- [Validation gate](#validation-gate)
- [License](#license)

## Use it

```rust
use jai_inference_rate_limiter_adapter::{Admission, Config, RateLimiter, RateLimitSnapshot};
use std::time::Duration;

// `build()` panics on degenerate values; `try_build()` returns `ConfigError`.
let config = Config::builder()
    .max_concurrent(5)
    .slot_ttl(Duration::from_secs(300))
    .max_requests_per_minute(60)
    .try_build()
    .expect("valid configuration");
let rl = RateLimiter::new(config);

// Unbounded, or bounded: waits for BOTH capacity and rate budget, gives up
// with `AcquireError::TimedOut` without consuming a rate token:
let slot = rl.try_acquire_for(Duration::from_secs(2)).expect("acquired");

slot.extend(Duration::from_secs(60)); // a request that legitimately runs long
// ... make the inference request ...
drop(slot); // returns the slot to the pool

// Weighted cost (R2): `acquire_cost` / `try_acquire_cost` /
// `try_acquire_for_cost` spend `cost` units of the RPM budget; the plain
// methods above are exactly cost 1. A cost above the configured limit can
// never be admitted: it is refused at once with
// `AcquireError::CostTooLarge` (nothing spent); with RPM limiting off any
// cost is accepted by capacity alone.
use std::num::NonZeroU32;
let heavy = rl.try_acquire_for_cost(Duration::from_secs(2), NonZeroU32::new(3).unwrap());
if let Ok(slot) = heavy {
    // ... a request worth 3 units ...
    drop(slot);
}

// Shadow mode (R6): every request is admitted immediately — never parked,
// shed or timed out — while the lease is still tracked and the rate token
// still recorded. The kill switch flips enforcement at runtime.
let shadow = RateLimiter::new(
    Config::builder()
        .max_concurrent(2)
        .mode(Mode::Shadow)
        .try_build()
        .expect("valid configuration"),
);
let _probe = shadow.acquire().expect("shadow never refuses");
shadow.set_enforced(false); // every later acquire takes the shadow path
assert!(!shadow.is_enforced());

// Admission probe (R10): a read-only orchestration hint — what a cost-1
// `try_acquire` would decide right now. It reports the enforced decision:
// shadow mode and the kill switch do not flip it, and `try_acquire()`
// remains the authoritative reservation.
match rl.admission() {
    Admission::Ready => {}
    Admission::Busy => {} // parked waiters, full capacity, or the class rule
    Admission::RateLimited { retry_after } => {} // budget full; the edge is known
}

// Rate-limit snapshot (R5): the cheap, header-ready view of the RPM window
// — limit, window, remaining budget and the time until the earliest grant
// leaves it. `None` when RPM limiting is off.
if let Some(snap) = rl.rate_limit_snapshot() {
    let _ = (snap.limit, snap.window, snap.remaining, snap.reset_after);
}

let s = rl.stats(); // active, available (effective limit - active, saturating),
                    // concurrency_limit, max_concurrent, waiting, expired_total,
                    // rpm_used (summed weight), rpm_remaining, rpm_limit,
                    // admitted_total, shed_total, timed_out_total,
                    // shadow_blocked_total, wait_nanos_total, oldest_wait
```

The crate root is the whole public surface: `Config`, `Builder`, `ConfigError`,
`Mode`, `RateLimiter`, `Slot`, `Stats`, `Admission`, `RateLimitSnapshot`,
`KeyedRateLimiter`, `KeyedOptions`, `ClassSpec`, `AdaptiveSpec`, `AcquireError`,
`AcquireTimeout`, `OverloadedError`, `ExhaustedError`, `CostTooLargeError`,
`UnknownClassError`.

## Priority classes (R8)

`Config.classes` declares named priority classes with reserved shares. Each
`ClassSpec { name, reserved_permille }` reserves
`floor(max_concurrent * reserved_permille / 1000)` slots; the shared
(unclassified) tier keeps whatever the named classes did not reserve
(`max_concurrent.saturating_sub(sum)`). Acquire class slots with
`acquire_class` / `try_acquire_class` / `try_acquire_for_class`; the existing
non-class methods use the shared tier. An unknown class name is refused at
once with `AcquireError::UnknownClass` carrying the name — never parked,
never timed out, nothing spent (the `Option` path refuses it as `None`).

```rust
use jai_inference_rate_limiter_adapter::{ClassSpec, Config, RateLimiter};
use std::time::Duration;

let rl = RateLimiter::new(
    Config::builder()
        .max_concurrent(10)
        .slot_ttl(Duration::from_secs(300))
        .class(ClassSpec {
            name: "interactive".to_string(),
            reserved_permille: 400, // 4 of the 10 slots
        })
        .try_build()
        .expect("valid configuration"),
);
// The shared tier keeps 6 slots; "interactive" reserves 4.
let _shared = rl.try_acquire().expect("shared slot");
let _interactive = rl
    .try_acquire_class("interactive")
    .expect("class slot within its reserve");
assert!(rl.try_acquire_class("ghost").is_none()); // unknown class, at once
```

Admission of a tier requires capacity plus the class rule: with `in_use`
total, `in_use_k` per tier and class `c`,
`unused_reserved_others = Σ_{k ≠ c} max(0, reserved_k - in_use_k)`, and a
grant is admissible only while
`in_use + 1 + unused_reserved_others <= max_concurrent` — a class may use
only the capacity left after protecting every other class's unclaimed
reserve — plus the rate budget of its cost. Every admission counts its slot
in its tier's `in_use` for the lease lifetime; release (drop or reclaim)
decrements it exactly once.

Fairness: the earliest parked waiter is admitted when its bounds allow; a
waiter blocked only by its own class's share is skipped by later waiters
whose bounds allow (their arrival order preserved among them), while a waiter
blocked by total capacity or by the rate budget still holds the head position
exactly as before. Single-tier configs (no classes) behave exactly as in
earlier phases. Shadow mode admits regardless and counts
`shadow_blocked_total` when the enforced decision (including the class rule)
would have refused.

`try_build` rejects: more than 16 classes, an empty or duplicate name, a
`reserved_permille` above 1000, or a sum above 1000 — each with
`ConfigError::InvalidClasses` whose message names `classes`.

## Adaptive concurrency limit (R9)

`Config.adaptive` enables a sample-driven adaptive concurrency limit:
`AdaptiveSpec { min_concurrency, increase_every, queue_tolerance_permille }`.
The pool admits against an effective `limit` that starts at
`max_concurrent` and moves deterministically with the latencies you feed
it through `observe_latency` — no wall clock, fully deterministic:

```rust
use jai_inference_rate_limiter_adapter::{AdaptiveSpec, Config, RateLimiter};
use std::time::Duration;

let rl = RateLimiter::new(
    Config::builder()
        .max_concurrent(8)
        .slot_ttl(Duration::from_secs(300))
        .adaptive(AdaptiveSpec {
            min_concurrency: 2,             // hard floor of the limit
            increase_every: 3,              // recover one slot per 3 good samples
            queue_tolerance_permille: 100,  // 10% above min_rtt counts as queuing
        })
        .try_build()
        .expect("valid configuration"),
);

// Feed every completed request's latency to the controller.
rl.observe_latency(Duration::from_micros(120));
rl.observe_latency(Duration::from_millis(50)); // a spike shrinks the limit
assert!(rl.effective_concurrency() <= 8);
let s = rl.stats();
// s.concurrency_limit is the effective limit; s.available is it minus
// active, saturating.
```

The first sample seeds the estimators (`short`, `long`, `min_rtt`) and
keeps the limit. Then `min_rtt = min(min_rtt, n)`,
`short = (3*short + n) / 4`, `long = (63*long + n) / 64`; a sample
queues when `short > min_rtt + min_rtt * tolerance / 1000`, which
shrinks the limit per `limit * min_rtt / short` (floored at
`min_concurrency`); otherwise after `increase_every` consecutive
non-queuing samples the limit climbs by one slot, up to
`max_concurrent` — a recovery signals exactly the parked waiters the
recovered capacity admits. Enforced admission parks at `in_use ==
limit`; the limit never exceeds `max_concurrent` (the runtime
`set_max_concurrent` clamps it) and stays inside
`[min(min_concurrency, max_concurrent), max_concurrent]` — the floor never
exceeds the new max and raising the max back restores it (S13) — so
`in_use <= max_concurrent` still
holds in enforced mode — shadow admissions still exceed it, and
`shadow_blocked_total` counts the enforced decision, which reads the
adaptive limit. Class reserves (R8) stay computed from `max_concurrent`.
With adaptive off (the default) `observe_latency` is a cheap no-op and
everything behaves exactly as before. `try_build` rejects
`min_concurrency` 0 or above `max_concurrent`, `increase_every` 0 and
`queue_tolerance_permille` above 1000 — each with
`ConfigError::InvalidAdaptive` whose message names `adaptive`.

## Keyed rate limiting (R1)

`KeyedRateLimiter` maps string keys — a tenant, a model, a caller identity —
to independent `RateLimiter` pools built from the same `Config`: same budget,
same limits, fully separate state. Exhausting one key's capacity or rate
budget never touches another key's.

```rust
use jai_inference_rate_limiter_adapter::{Config, KeyedOptions, KeyedRateLimiter};
use std::time::Duration;

let config = Config::builder()
    .max_concurrent(5)
    .slot_ttl(Duration::from_secs(300))
    .max_requests_per_minute(60)
    .try_build()
    .expect("valid configuration");
let keyed = KeyedRateLimiter::try_new(
    config,
    KeyedOptions {
        max_keys: 1024,      // the table never holds more than this many keys
        idle_ttl: Duration::from_secs(300), // idle longer than this -> evictable
    },
)
.expect("valid keyed options");

let slot = keyed.acquire("tenant-42").expect("acquired for tenant-42");
// ... make the inference request ...
drop(slot);

assert!(keyed.stats("tenant-42").is_some()); // per-key snapshot
assert!(keyed.stats("nobody").is_none());    // unknown key
assert_eq!(keyed.len(), 1);                  // live keys in the table
keyed.evict_idle();                          // sweep keys idle beyond idle_ttl
```

The key table is **bounded** (memory-DoS safety): it never holds more than
`max_keys` entries. On a miss with the table full, the limiter evicts one
idle key — the least recently used — and inserts the new key; when every
entry is live, the request is refused immediately with
`AcquireError::Overloaded` and nothing is allocated for it. A key is *idle*
when it has no active lease, no parked waiter, and has not been touched for
`idle_ttl` ("touched" = an acquire-path call for that key; reads do not
touch). `evict_idle()` sweeps those keys on demand. Eviction is lazy — on
access and on `evict_idle()` — never on a background thread. The table is
sharded across a fixed number of interior mutex shards so unrelated keys do
not contend; zero external dependencies.

An evicted key's budget does **not** survive: `stats(key)` is `None` for an
unknown or evicted key, and a later access to an evicted key starts from a
fresh limiter. `try_new` rejects `max_keys` 0 and a zero `idle_ttl`, each
error naming the field.

**Identity note:** keys must come from an **authenticated principal** — a
verified credential, tenant id or model id the server itself resolved —
never a raw client-supplied header (`X-Forwarded-For`, `Forwarded`,
`X-Request-Id`, body fields). A client-chosen key lets one client mint
unlimited keys and walk around the `max_keys` bound, or pin another
tenant's key.

## Errors a caller must handle

| Type | Returned by | Meaning |
| --- | --- | --- |
| `ConfigError` | `Builder::try_build()` | a degenerate configuration, one variant per rejected field |
| `AcquireError` | `RateLimiter::acquire()` / `RateLimiter::try_acquire_for()` (and the cost / class variants) | the acquire error contract: `Exhausted`, `Overloaded`, `TimedOut`, `CostTooLarge` or `UnknownClass` |
| `OverloadedError` | inside `AcquireError::Overloaded` | a bound is full and the caller is refused at once — no ticket, no capacity, no rate token. `kind` says which: `OverloadKind::WaitQueue` (the bounded wait queue, `Config.max_waiters`) or `OverloadKind::KeyTable` (a `KeyedRateLimiter` table full of live keys, `KeyedOptions.max_keys`); `bound` carries the configured value of that bound |
| `AcquireTimeout` | inside `AcquireError::TimedOut` | no slot granted before the deadline; consumes no rate token |
| `ExhaustedError` | inside `AcquireError::Exhausted` | unreachable through a validated builder |
| `CostTooLargeError` | inside `AcquireError::CostTooLarge` (blocking cost paths) | the weighted cost exceeds the configured RPM limit: refused at once (never parked, never timed out), no ticket, no capacity, no rate token |
| `UnknownClassError` | inside `AcquireError::UnknownClass` (class paths) | the acquire named a class the limiter was not configured with: refused at once (never parked, never timed out), no ticket, no capacity, no rate token; `class` carries the name. The `Option` path (`try_acquire_class`) refuses an unknown class as `None` |

`None` for `max_requests_per_minute` means no rate limit. Use `try_build()` and
handle `ConfigError` for runtime-wrong values; `build()` panics by contract.

## Behaviors worth knowing

- **Reclamation is not cancellation.** A reclaimed lease frees logical capacity
  only; the request behind it may still be in flight. Enforcing a real timeout
  on your HTTP request is the caller's job.
- **Late drops and renewals are generation-guarded.** A `Slot` dropped or
  extended after its lease was reclaimed is a no-op.
- **FIFO-fair.** Blocking waiters take capacity strictly in ticket order;
  `try_acquire` never takes capacity while a waiter is parked. FIFO holds with
  weighted costs (R2): a head waiter whose cost does not fit the remaining
  budget holds the head position and always wakes and admits at a finite slide
  edge; a waiter behind it never jumps the queue.
- **Weighted cost per request (R2).** `max_requests_per_minute` is a budget of
  units per `rate_window`: each grant records `(Instant, weight)` and a grant of
  cost `c` is admitted only while the summed live weights plus `c` fit the
  limit (memory stays bounded by the limit — every weight is at least 1). The
  plain `acquire` / `try_acquire` / `try_acquire_for` are exactly cost 1;
  `acquire_cost` / `try_acquire_cost` / `try_acquire_for_cost` take a
  `NonZeroU32`. A cost larger than the configured limit can never be admitted:
  with RPM limiting on it is refused at once with `AcquireError::CostTooLarge`
  (never parked, never timed out, nothing spent — shadow mode included); a
  waiter already parked when a runtime RPM lowering or enable puts its cost
  above the limit retires with the same error promptly (the setter signals
  exactly those waiters; no debit, no stale ticket); with RPM limiting off any
  cost is accepted by capacity alone. A refused or
  timed-out cost acquire spends nothing. `Stats.rpm_used` is the summed weight
  inside the window (identical to the grant count when every cost is 1) and
  `Stats.rpm_remaining` the budget left (`None` when RPM limiting is off).
- **A bounded waiter queue sheds instead of growing.** `Config.max_waiters`
  (`Option<usize>`, default `None` = unbounded) caps the parked queue: a caller
  that cannot be admitted immediately and finds the queue full is refused at
  once with `AcquireError::Overloaded` — no ticket, no capacity, no rate token,
  queue length unchanged. `Some(0)` never parks. A degenerate zero-limit
  configuration still surfaces `ExhaustedError` — never `Overloaded`, never a
  hang.
- **Priority classes (R8).** `Config.classes` declares named classes with
  reserved shares (`ClassSpec { name, reserved_permille }`, at most 16,
  non-empty unique names, each share `0..=1000` and the sum within 1000 —
  `try_build` rejects anything else with `ConfigError::InvalidClasses` naming
  `classes`). Each class reserves `floor(max_concurrent *
  reserved_permille / 1000)` slots; the shared tier keeps the rest. Acquire
  with `acquire_class` / `try_acquire_class` / `try_acquire_for_class`; the
  non-class methods use the shared tier. Admission requires capacity plus
  the class rule (`in_use + 1 + unused_reserved_others <= max_concurrent`,
  protecting every other tier's unclaimed reserve) plus the rate budget; per
  tier `in_use` returns exactly once on drop and TTL reclaim. An unknown
  class is refused at once with `AcquireError::UnknownClass` carrying the
  name. Fairness: a class-blocked head waiter is skipped by admissible later
  waiters (arrival order preserved among them); a capacity- or rate-blocked
  head still holds the queue. Single-tier configs behave exactly as before;
  shadow mode admits regardless and counts `shadow_blocked_total` when the
  enforced decision (including the class rule) would have refused.
- **Adaptive concurrency limit (R9).** `Config.adaptive` moves the admission
  limit with the observed latencies (`observe_latency`,
  `effective_concurrency`, `Stats.concurrency_limit`): a spike shrinks the
  limit per `limit * min_rtt / short` floored at `min_concurrency`, stable
  samples recover one slot per `increase_every` non-queuing samples up to
  `max_concurrent` (signalling the parked waiters it admits); enforced
  admission parks at `in_use == limit`, the limit never exceeds
  `max_concurrent`, and with adaptive off `observe_latency` is a no-op.
  See [Adaptive concurrency limit (R9)](#adaptive-concurrency-limit-r9).
- **`stats()` is a snapshot** — fine for dashboards and logs, not exact invariants.
- **Admission probe (R10).** `admission()` is a read-only orchestration hint:
  what a cost-1 `try_acquire` would decide right now, under the acquire paths'
  precedence — parked waiters, full capacity or the class rule refusing the
  shared tier are `Admission::Busy`; an
  exhausted rate budget is `Admission::RateLimited { retry_after }` with the
  exact earliest slide edge for a cost-1 grant; otherwise `Admission::Ready`.
  It consumes no ticket, no capacity and no rate budget, and takes the pool
  lock briefly. It reports the **enforced** decision: shadow mode and the kill
  switch are the documented exception to enforcement and the probe does not
  reproduce them (nor the per-acquire `enforce_permille` sample, which
  consumes the sequence counter). `try_acquire()` remains the authoritative
  non-blocking reservation.
- **Rate-limit snapshot (R5).** `rate_limit_snapshot()` is the cheap,
  header-ready view of the RPM window: `RateLimitSnapshot { limit, window,
  remaining, reset_after }` — `remaining` saturating, `reset_after` the time
  until the earliest grant leaves the window (`None` when the window holds no
  grant) — or `None` when RPM limiting is off. Like `stats()`, a snapshot and
  not a consistent view. Consumers (e.g. `providers/omlx` serve) turn it into
  the IETF draft-12 `RateLimit-Policy` / `RateLimit` headers.
- **Shadow mode, the enforce fraction, and the kill switch (R6).** Enforcement
  is a decision: an acquire is enforced when `mode == Mode::Enforce`, the
  runtime kill switch (`set_enforced`/`is_enforced`, initially on) is on, and
  the deterministic `enforce_permille` sample (default `1000`, valid `0..=1000`,
  out of range rejected by `try_build` naming the key) selects it — with a
  monotonic sequence counter `n`, enforced when
  `floor((n+1)*p/1000) > floor(n*p/1000)`: `p=1000` always, `p=0` never,
  `p=500` every other admission, evenly spread. An unenforced acquire is
  admitted immediately — never parks, never sheds, never times out — yet the
  lease is still tracked (TTL, generation-guarded drop, reclaim) and a rate
  token is still recorded while the window has room.
  `Stats.shadow_blocked_total` counts admissions whose enforced decision would
  have refused at that instant (capacity or RPM budget already exhausted).
  **Documented exception:** `in_use <= max_concurrent` holds in enforced mode;
  shadow admissions may exceed it and `available` saturates to 0.
- **Extended stats (R7).** `Stats` gained five additive fields: `admitted_total`
  (successful grants from every acquire path), `shed_total` (callers refused at
  once because the bounded wait queue was full), `timed_out_total` (bounded
  acquires that gave up), `wait_nanos_total` (saturating sum of the parked time
  of waiters that were later admitted — a waiter admitted immediately without
  parking contributes zero), and `oldest_wait` (`Option<Duration>`: the head
  parked waiter's age right now, `None` when the queue is empty). All existing
  fields keep their name and meaning; `Stats` stays `Copy`.

## Thread budget and benchmarks

Every thread spawn under `tests/` goes through `spawn_bounded`
(`tests/common/mod.rs`), which refuses to exceed a per-test budget: default
**32** threads, hard ceiling **64** (enforced by the code itself). Override with
`JAI_RL_TEST_MAX_THREADS=<n>` (1..=64; above 64 is clamped). The timing and
throughput exercises in `tests/benchmarks.rs` are `#[ignore]`d and never run in
a routine `cargo test`.

```sh
cargo test --test benchmarks -- --test-threads=1                      # correctness set
cargo test --test benchmarks -- --include-ignored --test-threads=1    # opt-in timing
JAI_RL_TEST_MAX_THREADS=16 cargo test --test benchmarks -- --test-threads=1
```

## Validation gate

```sh
cargo fmt --check && cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test --all
```

## License

MIT — see [LICENSE.md](../LICENSE.md).
