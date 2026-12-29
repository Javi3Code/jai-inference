//! jai-inference-rate-limiter-adapter — slot-based concurrency control with TTL reclamation.
//!
//! A lightweight, provider-agnostic rate limiter for AI inference endpoints.
//! Acquire a **Slot**, hold it while making a request, and drop it when done.
//! Leases held past their TTL are reclaimed lazily on acquire, so the pool
//! never starves and never exceeds `max_concurrent`. A long-running request
//! can renew its lease with [`Slot::extend`] instead of being reclaimed.
//!
//! # Lease reclamation is NOT request cancellation
//!
//! **A reclaimed lease is not proof that the underlying request stopped.**
//! Reclaim frees *logical* capacity only: the HTTP request behind a zombie
//! lease may still be in flight, still consuming the provider's resources.
//! This adapter has no way to observe or cancel it. Enforcing a real timeout
//! on your HTTP request is the caller's responsibility — set your client's
//! request timeout so that a dead request eventually stops on its own.
//! Treating reclaim as "the request is dead now" is the most dangerous
//! misunderstanding of this crate.
//!
//! # Fairness: strict FIFO
//!
//! This pool is **FIFO-fair**. Every blocking waiter
//! ([`RateLimiter::acquire`] / [`RateLimiter::try_acquire_for`]) takes a
//! monotonically increasing ticket when it starts waiting, and a waiter may
//! take capacity only while it holds the lowest outstanding ticket (the
//! head) **and** both capacity and the rate budget allow.
//! [`RateLimiter::try_acquire`] refuses while any waiter is parked — it
//! returns `None` ("would block") instead of taking capacity — so it can
//! never starve a parked thread. On release, reclaim, admission or
//! retirement, exactly the waiters that could now proceed are signalled —
//! each through the signal it registered in the ticket queue, never a storm
//! and never a wake aimed at the wrong waiter.
//!
//! With priority classes configured (R8) one refinement applies: a waiter
//! blocked *only* by its own class's share is skipped by later waiters
//! whose bounds allow (their arrival order preserved among them), while a
//! waiter blocked by total capacity or by the rate budget still holds the
//! head position exactly as before (see *Priority classes*).
//!
//! # Weighted cost per request (R2)
//!
//! [`Config::max_requests_per_minute`] is a budget of **units** per rate
//! window, not a count of requests: every grant records `(Instant, weight)`
//! in the sliding window, and a grant of cost `c` is admitted only while
//! the summed weights still inside the window plus `c` fit the limit (memory
//! stays bounded by the limit because every weight is at least 1).
//! [`RateLimiter::acquire_cost`], [`RateLimiter::try_acquire_cost`] and
//! [`RateLimiter::try_acquire_for_cost`] acquire weighted slots; the
//! existing `acquire` / `try_acquire` / `try_acquire_for` are exactly
//! cost 1. A cost larger than the configured limit can never be admitted:
//! with RPM limiting on it is refused at once with
//! [`AcquireError::CostTooLarge`] (never parked, never timed out, nothing
//! spent — shadow mode included, since the grant could never be recorded);
//! with RPM limiting off (`None`) any cost is accepted by capacity alone.
//! A refused or timed-out cost acquire spends nothing. [`Stats::rpm_used`]
//! is the summed weight inside the window and [`Stats::rpm_remaining`] the
//! budget left. FIFO fairness holds with costs: a head waiter whose cost
//! does not fit holds the head position and always wakes and admits at a
//! finite slide edge.
//!
//! # Priority classes (R8)
//!
//! [`Config::classes`] declares named priority classes with reserved
//! shares: [`ClassSpec { name, reserved_permille }`]. Each class reserves
//! `floor(max_concurrent * reserved_permille / 1000)` slots; the shared
//! (unclassified) tier keeps whatever the named classes did not reserve
//! (`max_concurrent.saturating_sub(sum)`). Acquire class slots with
//! [`RateLimiter::acquire_class`], [`RateLimiter::try_acquire_class`] and
//! [`RateLimiter::try_acquire_for_class`]; the existing non-class methods
//! use the shared tier. An unknown class name is refused at once with
//! [`AcquireError::UnknownClass`] carrying the name — never parked, never
//! timed out, nothing spent.
//!
//! Admission of a tier requires capacity plus the class rule: with
//! `in_use` total, `in_use_k` per tier and class `c`,
//! `unused_reserved_others = Σ_{k ≠ c} max(0, reserved_k - in_use_k)`, and
//! a grant is admissible only while
//! `in_use + 1 + unused_reserved_others <= max_concurrent` — a class may
//! use only the capacity left after protecting every other class's
//! unclaimed reserve — plus the rate budget of its cost. Every admission
//! counts its slot in its tier's `in_use` for the lease lifetime; release
//! (drop or reclaim) decrements it exactly once.
//!
//! Fairness with classes: the earliest parked waiter is admitted when its
//! bounds allow; a waiter blocked only by its own class's share is skipped
//! by later waiters whose bounds allow (their arrival order preserved among
//! them), while a waiter blocked by total capacity or by the rate budget
//! still holds the head position exactly as before. Single-tier configs
//! (no classes) behave exactly as in earlier phases. Shadow mode admits
//! regardless and counts [`Stats::shadow_blocked_total`] when the enforced
//! decision (including the class rule) would have refused.
//!
//! # Adaptive concurrency limit (R9)
//!
//! [`Config::adaptive`] configures a sample-driven adaptive concurrency
//! limit: [`AdaptiveSpec { min_concurrency, increase_every,
//! queue_tolerance_permille }`]. The pool admits against an effective
//! `limit` that starts at `max_concurrent` and moves deterministically
//! with the latencies the consumer observes through
//! [`RateLimiter::observe_latency`] — no wall clock: a latency spike
//! (short EWMA above `min_rtt` plus the queue tolerance) shrinks the
//! limit per `limit * min_rtt / short`, floored at `min_concurrency`;
//! stable samples recover one slot per `increase_every` consecutive
//! non-queuing samples, up to `max_concurrent`. A recovered slot signals
//! exactly the parked waiters it admits. [`RateLimiter::effective_concurrency`]
//! reports the current limit; [`Stats::concurrency_limit`] and the
//! saturating [`Stats::available`] expose it. Admission parks at
//! `in_use == limit`; the limit never exceeds `max_concurrent`, so
//! `in_use <= max_concurrent` still holds in enforced mode (shadow
//! admissions still exceed it, and the enforced decision that
//! `shadow_blocked_total` counts uses the adaptive limit). With adaptive
//! off (the default) [`RateLimiter::observe_latency`] is a cheap no-op
//! and everything behaves exactly as in earlier phases.
//!
//! ```
//! use jai_inference_rate_limiter_adapter::{ClassSpec, Config, RateLimiter};
//! use std::time::Duration;
//!
//! let rl = RateLimiter::new(
//!     Config::builder()
//!         .max_concurrent(10)
//!         .slot_ttl(Duration::from_secs(30))
//!         .class(ClassSpec {
//!             name: "interactive".to_string(),
//!             reserved_permille: 400,
//!         })
//!         .try_build()
//!         .expect("valid configuration"),
//! );
//! // The shared tier keeps 6 slots; "interactive" reserves 4.
//! let _shared = rl.try_acquire().expect("shared slot");
//! let _interactive = rl
//!     .try_acquire_class("interactive")
//!     .expect("class slot within its reserve");
//! // An unknown class is refused at once, naming it.
//! assert!(rl.try_acquire_class("ghost").is_none());
//! ```
//!
//! # Bounded waiter queue
//!
//! [`Config::max_waiters`] caps how many callers may park: with
//! `Some(n)` the ticket queue never holds more than `n` waiters. A caller
//! that cannot be admitted immediately and finds the queue full is refused
//! at once with [`AcquireError::Overloaded`] — it takes no ticket, no
//! capacity and no rate budget. `Some(0)` never parks: every caller that
//! cannot be admitted immediately is refused. The default (`None`) is
//! unbounded, the pre-bound behaviour. A degenerate zero-limit
//! configuration keeps surfacing [`AcquireError::Exhausted`] — never
//! `Overloaded`, never a hang — whatever the bound says.
//!
//! # Shadow mode, the enforce fraction, and the kill switch
//!
//! Enforcement is a decision, not a property of the acquire paths: an
//! acquire is enforced when `mode == [`Mode::Enforce`]`, the runtime kill
//! switch ([`RateLimiter::set_enforced`]) is on, and a deterministic
//! sample of [`Config::enforce_permille`] selects the request (with a
//! monotonic sequence counter `n`, enforced when
//! `floor((n+1)*p/1000) > floor(n*p/1000)` — `p=1000` always, `p=0`
//! never, `p=500` every other admission, evenly spread).
//!
//! An acquire whose effective decision is **not** enforced is admitted
//! immediately — never parks, never sheds, never times out — yet the lease
//! is still a full lease (TTL deadline, generation-guarded drop, lazy
//! reclaim) and a rate token is still recorded while the RPM window has
//! room. [`Stats::shadow_blocked_total`] counts the admissions whose
//! enforced decision would have refused at that instant (capacity or RPM
//! budget already exhausted before the grant), so shadow mode doubles as a
//! safe rollout: watch what enforcement *would* have done before turning
//! it on. `set_enforced(false)` is the runtime kill switch: every later
//! acquire takes the shadow path; `set_enforced(true)` restores
//! enforcement subject to the configured mode and sample.
//!
//! **Documented exception:** `in_use <= max_concurrent` holds in enforced
//! mode. Shadow admissions may exceed it, and `available` saturates to 0.
//!
//! # Runtime limit setters (S4)
//!
//! [`RateLimiter::set_max_concurrent`] and
//! [`RateLimiter::set_max_requests_per_minute`] change the effective
//! concurrency and RPM limits at runtime — the adaptive-control surface
//! next to the [`RateLimiter::set_enforced`] kill switch. Both validate
//! like the builder (zero concurrency, zero RPM and an absurd RPM are
//! rejected with [`ConfigError`], changing nothing) and take effect for
//! every later acquire. Lowering the concurrency limit never orphans
//! in-flight leases: they keep full lease semantics (drop, [`Slot::extend`],
//! TTL reclaim, generation guard) and the pool simply stops admitting new
//! leases until `in_use` falls below the new limit. Raising either limit
//! signals exactly the parked waiters the new budget admits. Lowering the
//! RPM limit below a parked waiter's weighted cost retires that waiter
//! promptly with [`AcquireError::CostTooLarge`] — the setter signals
//! exactly those waiters (a raise or an unchanged limit never does), no
//! debit, no stale ticket. Class reserves
//! (R8) are recomputed from the effective limit. [`Stats::max_concurrent`]
//! and the existing [`Stats::rpm_limit`] /
//! [`RateLimiter::rate_limit_snapshot`] report the effective limits.
//!
//! A head waiter blocked *only* by the rate budget holds the head position
//! (head-of-line): a capacity-ready waiter behind it waits its turn. This
//! cannot deadlock — the sliding window always frees a grant at a finite,
//! known instant, and every parked waiter computes that same wake deadline,
//! so the head always wakes and admits when the budget returns.
//!
//! **No wake can be lost.** Signalling always happens under the state lock
//! and a waiter rechecks the state under that same lock immediately before
//! parking on its own signal, so no signal can race the park; and every
//! park carries a bounded timeout — a lease deadline, the rate window's
//! slide edge, or the caller's deadline — so even a wake with no event
//! behind it expires on its own. No waiter can remain parked after the
//! queue drains.
//!
//! # Thread safety
//!
//! [`RateLimiter`] is `Send + Sync` (cloneable, shareable across threads;
//! clones share the same internal state). [`Slot`] is `Send` — the drop
//! that releases the lease runs on whichever thread drops it — and also
//! `Sync`: its `&self` methods are lock-guarded and safe to call from
//! several threads at once. Compile-time assertions in this module verify
//! both bounds.
//!
//! # Observability
//!
//! [`RateLimiter::stats`] returns a plain `Copy` snapshot of the pool
//! counters (active, available, waiting, expired leases, RPM usage, the
//! effective limits, plus the R7 cumulative totals — admitted, shed, timed
//! out — the saturating sum of parked wait time, and the head parked
//! waiter's age). It is a cheap snapshot, not a consistent view, and needs
//! no background thread or metrics dependency.
//!
//! # Admission probe (R10)
//!
//! [`RateLimiter::admission`] is a read-only orchestration hint: what a
//! cost-1 [`RateLimiter::try_acquire`] would decide right now —
//! [`Admission::Ready`], [`Admission::Busy`] (parked waiters, full capacity,
//! or the class rule refusing the shared tier) or [`Admission::RateLimited`]
//! (an exhausted rate budget, with the exact earliest slide edge for a
//! cost-1 grant). It consumes nothing,
//! allocates nothing and takes the pool lock briefly. It reports the
//! **enforced** decision: shadow mode and the kill switch are the documented
//! exception to enforcement and the probe does not reproduce them, and the
//! per-acquire `enforce_permille` sample is not reproduced either (sampling
//! consumes the sequence counter, which a probe must not do). `try_acquire()`
//! remains the authoritative non-blocking reservation.
//!
//! # Rate-limit snapshot (R5)
//!
//! [`RateLimiter::rate_limit_snapshot`] is the cheap, header-ready view of
//! the RPM window — [`RateLimitSnapshot`]: limit, window length, remaining
//! budget (saturating) and the time until the earliest grant leaves it
//! (`None` when the window holds no grant) — or `None` when RPM limiting is
//! off. Like [`Stats`], a snapshot and not a consistent view.
//!
//! # Keyed rate limiting (R1)
//!
//! [`KeyedRateLimiter`] maps string keys (a tenant, a model, a caller
//! identity) to independent [`RateLimiter`] pools built from the same
//! [`Config`]: exhausting one key's capacity or rate budget never touches
//! another key's. The key table is **bounded** — never more than
//! [`KeyedOptions::max_keys`] entries — so a flood of distinct keys cannot
//! grow memory without limit: on a miss with the table full it evicts one
//! idle key (least recently used) and inserts the new key; when every entry
//! is live it refuses immediately with [`AcquireError::Overloaded`] and
//! allocates nothing. A key is *idle* when it has no active lease, no parked
//! waiter, and has not been touched for [`KeyedOptions::idle_ttl`];
//! [`KeyedRateLimiter::evict_idle`] sweeps those keys. Eviction is lazy —
//! on access and on `evict_idle` — never on a background thread. An evicted
//! key's budget does not survive: [`KeyedRateLimiter::stats`] is `None` for
//! an unknown or evicted key, and a later access starts from a fresh
//! limiter. The table is sharded across a fixed number of interior mutex
//! shards so unrelated keys do not contend, with zero external dependencies.
//!
//! **Identity discipline:** keys must come from an authenticated principal —
//! a verified credential, tenant id or model id the server itself resolved —
//! never a raw client-supplied header. A client-chosen key lets one client
//! mint unlimited keys and walk around the bound.
//!
//! # Architecture
//!
//! The adapter is **agnostic** — any provider can use it. Concrete providers
//! (OMLX, Nan, etc.) are separate crates that depend on this one.
//!
//! ```text
//! rate-limiter-adapter (core)
//!   ├── omlx-provider     (plugin)
//!   ├── nan-provider      (plugin)
//!   └── pi-extension      (plugin)
//! ```
//!
//! # Example
//!
//! ```no_run
//! use jai_inference_rate_limiter_adapter::{Config, Mode, RateLimiter};
//! use std::time::Duration;
//!
//! let config = Config::builder()
//!     .max_concurrent(5)
//!     .slot_ttl(Duration::from_secs(300))
//!     .max_requests_per_minute(60)
//!     .try_build()
//!     .expect("valid configuration");
//! let rl = RateLimiter::new(config);
//!
//! // Wait at most 2 s for capacity and rate budget; gives up without
//! // consuming a rate token if the budget never frees.
//! let slot = rl.try_acquire_for(Duration::from_secs(2)).expect("acquired");
//!
//! // A request that legitimately runs long can renew its lease.
//! slot.extend(Duration::from_secs(60));
//! // … make the inference request …
//! drop(slot); // returns the slot to the pool
//!
//! // Weighted cost (R2): a grant spends its cost against the RPM budget;
//! // a cost above the configured limit is refused at once with
//! // `AcquireError::CostTooLarge`, spending nothing.
//! let _heavy = rl
//!     .acquire_cost(std::num::NonZeroU32::new(3).expect("3 is non-zero"))
//!     .expect("cost 3 fits the 60-unit budget");
//! drop(_heavy);
//!
//! // Shadow mode admits every request immediately while keeping the
//! // accounting; the kill switch flips enforcement at runtime.
//! let shadow = RateLimiter::new(
//!     Config::builder()
//!         .max_concurrent(2)
//!         .mode(Mode::Shadow)
//!         .try_build()
//!         .expect("valid configuration"),
//! );
//! let _probe = shadow.acquire().expect("shadow never refuses");
//! shadow.set_enforced(false); // every later acquire takes the shadow path
//! assert!(!shadow.is_enforced());
//!
//! let s = rl.stats();
//! println!(
//!     "active={} waiting={} expired_total={} admitted_total={} shed_total={} timed_out_total={} shadow_blocked_total={} wait_nanos_total={} oldest_wait={:?}",
//!     s.active,
//!     s.waiting,
//!     s.expired_total,
//!     s.admitted_total,
//!     s.shed_total,
//!     s.timed_out_total,
//!     s.shadow_blocked_total,
//!     s.wait_nanos_total,
//!     s.oldest_wait
//! );
//! ```

mod clock;
mod keyed;
mod semaphore;
mod window;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use clock::test_clock;
pub use clock::{MonoClock, SystemClock};
pub use keyed::{KeyedOptions, KeyedRateLimiter};
pub use semaphore::Slot;

/// Enforcement mode (R6).
///
/// [`Mode::Enforce`] (the default) enforces every admission subject to the
/// runtime kill switch and the [`Config::enforce_permille`] sample.
/// [`Mode::Shadow`] never enforces: every acquire is admitted immediately
/// — never parks, never sheds, never times out — while the lease is still
/// tracked and a rate token is still recorded. See the crate docs for the
/// documented exception to `in_use <= max_concurrent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Enforce every admission (subject to the kill switch and sample).
    #[default]
    Enforce,
    /// Admit every request immediately; record what enforcement would
    /// have refused in [`Stats::shadow_blocked_total`].
    Shadow,
}

// Compile-time thread-safety verification for the documented bounds:
// `RateLimiter` is `Send + Sync`; `Slot` is `Send` (movable across threads)
// and also `Sync` (its `&self` methods take the pool lock briefly). If a
// future change breaks either bound, this fails to compile.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<RateLimiter>();
    assert_send_sync::<Slot>();
    assert_send_sync::<KeyedRateLimiter>();
};

/// Default length of the requests-per-minute window.
const DEFAULT_RATE_WINDOW: Duration = Duration::from_secs(60);

/// Configuration for the rate limiter.
///
/// Fields are `pub` for inspection and interop, but the supported way to
/// build a config is [`Config::builder`]: struct literals and `Default`
/// bypass the validation that [`Builder::build`] / [`Builder::try_build`]
/// enforce, and can produce a limiter that admits nothing.
#[derive(Debug, Clone)]
pub struct Config {
    /// Maximum concurrent slots allowed. Must be at least 1.
    pub max_concurrent: usize,
    /// How long a lease may be held before it's reclaimed (even if not
    /// dropped). Must be greater than zero. Remember that reclaim frees
    /// *logical* capacity only — it is not proof the underlying request
    /// stopped (see the crate docs).
    pub slot_ttl: Duration,
    /// Budget of units admitted per rate window (exact sliding window, R2):
    /// every grant records `(Instant, weight)` and spends its weighted cost
    /// against the budget — a grant of cost `c` is admitted only while the
    /// summed weights still inside the window plus `c` fit the limit. The
    /// cost-1 acquire methods (`acquire` / `try_acquire` /
    /// `try_acquire_for`) spend exactly one unit. `None` disables
    /// request-rate limiting (concurrency only) and any cost is then
    /// accepted; a cost above the limit can never be admitted
    /// ([`AcquireError::CostTooLarge`]). `Some(0)` is invalid: a zero limit
    /// can never admit a grant.
    pub max_requests_per_minute: Option<usize>,
    /// Length of the request-rate window. Defaults to one minute. Must be
    /// greater than zero.
    pub rate_window: Duration,
    /// Bound on the parked waiter queue. `None` (the default) is
    /// unbounded — every caller that cannot be admitted immediately parks
    /// and waits its turn. `Some(n)` caps the queue at `n` parked waiters:
    /// a caller that cannot be admitted immediately and finds the queue
    /// full is refused at once with [`AcquireError::Overloaded`], taking
    /// no ticket, no capacity and no rate budget. `Some(0)` never parks:
    /// every caller that cannot be admitted immediately is refused.
    pub max_waiters: Option<usize>,
    /// Enforcement mode (R6). The default [`Mode::Enforce`] enforces every
    /// admission subject to the runtime kill switch and the
    /// `enforce_permille` sample; [`Mode::Shadow`] admits every request
    /// immediately without enforcing (see the crate docs).
    pub mode: Mode,
    /// Fraction of admissions the enforcement applies to, in permille
    /// (R6). Default `1000` (every admission); valid `0..=1000` — `0`
    /// never enforces, `500` enforces every other admission, evenly
    /// spread. The sample is deterministic: with a monotonic internal
    /// sequence counter `n`, an acquire is enforced when
    /// `floor((n+1)*p/1000) > floor(n*p/1000)`.
    pub enforce_permille: u16,
    /// Named priority classes with reserved shares (R8). Default empty:
    /// every acquire uses the shared tier, exactly as before classes
    /// existed. At most 16 classes, non-empty unique names, each
    /// `reserved_permille` within `0..=1000` and the sum within 1000 —
    /// [`Builder::try_build`] rejects anything else with
    /// [`ConfigError::InvalidClasses`] naming `classes`.
    pub classes: Vec<ClassSpec>,
    /// Sample-driven adaptive concurrency limit (R9). Default `None`: the
    /// effective limit stays at `max_concurrent` and
    /// [`RateLimiter::observe_latency`] is a cheap no-op. `Some(spec)`
    /// moves the admission limit deterministically with the observed
    /// latencies (see [`AdaptiveSpec`]); [`Builder::try_build`] rejects an
    /// invalid spec with [`ConfigError::InvalidAdaptive`] naming
    /// `adaptive`.
    pub adaptive: Option<AdaptiveSpec>,
}

impl Config {
    /// Returns a builder with sane defaults.
    pub fn builder() -> Builder {
        Builder::new()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_concurrent: 5,
            slot_ttl: Duration::from_secs(10),
            max_requests_per_minute: None,
            rate_window: DEFAULT_RATE_WINDOW,
            max_waiters: None,
            mode: Mode::Enforce,
            enforce_permille: 1000,
            classes: Vec::new(),
            adaptive: None,
        }
    }
}

/// A sample-driven adaptive concurrency limit specification (R9/S6).
///
/// The adaptive `limit` starts at [`Config::max_concurrent`] and moves
/// deterministically with the latencies observed through
/// [`RateLimiter::observe_latency`] (S7): a latency spike shrinks it per
/// `limit * min_rtt / short`, floored at [`Self::min_concurrency`];
/// stable samples recover one slot per [`Self::increase_every`]
/// consecutive non-queuing samples, up to `max_concurrent`. No wall clock
/// is involved — the samples drive the controller, so the behaviour is
/// fully deterministic. [`Builder::try_build`] rejects `min_concurrency`
/// 0 or above `max_concurrent`, `increase_every` 0 and
/// `queue_tolerance_permille` above 1000 with
/// [`ConfigError::InvalidAdaptive`] naming `adaptive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptiveSpec {
    /// The hard floor of the adaptive limit: while the controller moves
    /// the limit it never drops below this. Must be at least 1 and not
    /// above `max_concurrent`.
    pub min_concurrency: usize,
    /// Recovery cadence: after `increase_every` consecutive non-queuing
    /// latency samples the limit climbs by exactly one slot, up to
    /// `max_concurrent`. Must be at least 1.
    pub increase_every: usize,
    /// Queue tolerance in permille: a latency sample queues when the
    /// short EWMA exceeds `min_rtt + min_rtt * tolerance / 1000`. Must be
    /// within `0..=1000`.
    pub queue_tolerance_permille: u16,
}

/// A named priority class with a reserved share of the pool (R8/S2).
///
/// `reserved_permille` is the class's share of [`Config::max_concurrent`],
/// in permille (`0..=1000`): the class reserves
/// `floor(max_concurrent * reserved_permille / 1000)` slots, and the
/// shared (unclassified) tier keeps whatever the named classes did not
/// reserve. At most 16 classes may be declared, names must be non-empty
/// and unique, and the sum of the shares must not exceed 1000 —
/// [`Builder::try_build`] rejects anything else with
/// [`ConfigError::InvalidClasses`] naming `classes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassSpec {
    /// The class name: non-empty and unique among [`Config::classes`].
    /// Acquire class slots with [`RateLimiter::acquire_class`] and friends
    /// by this name; an unknown name is refused at once with
    /// [`AcquireError::UnknownClass`] carrying it.
    pub name: String,
    /// Reserved share of `max_concurrent`, in permille (`0..=1000`).
    pub reserved_permille: u16,
}

/// Builder for [`Config`].
#[derive(Debug, Clone)]
pub struct Builder {
    max_concurrent: usize,
    slot_ttl: Duration,
    max_requests_per_minute: Option<usize>,
    rate_window: Duration,
    max_waiters: Option<usize>,
    mode: Mode,
    enforce_permille: u16,
    classes: Vec<ClassSpec>,
    adaptive: Option<AdaptiveSpec>,
}

impl Builder {
    fn new() -> Self {
        Self::default()
    }

    /// Maximum concurrent slots. Must be at least 1; zero would make the
    /// pool admit nothing forever.
    pub fn max_concurrent(mut self, value: usize) -> Self {
        self.max_concurrent = value;
        self
    }

    /// TTL per lease before forced reclamation. Must be greater than zero:
    /// a zero TTL reclaims every lease the instant it starts. Reclaim frees
    /// *logical* capacity only — it is **not** proof the underlying request
    /// stopped, and the caller remains responsible for the real timeout of
    /// its HTTP request (see the crate docs).
    pub fn slot_ttl(mut self, value: Duration) -> Self {
        self.slot_ttl = value;
        self
    }

    /// Budget of units per rate window (sliding, R2): each grant spends its
    /// weighted cost against it; the cost-1 acquire methods spend one unit.
    /// Must be at least 1; zero would never admit a grant, so every
    /// acquisition would be refused, and a cost above the limit can never be
    /// admitted ([`AcquireError::CostTooLarge`]). Leave it unset (`None`) to
    /// disable RPM limiting instead — then any cost is accepted.
    pub fn max_requests_per_minute(mut self, value: usize) -> Self {
        self.max_requests_per_minute = Some(value);
        self
    }

    /// Length of the request-rate window (default: one minute). Must be
    /// greater than zero: a zero window would never admit a grant.
    pub fn rate_window(mut self, value: Duration) -> Self {
        self.rate_window = value;
        self
    }

    /// Bound the parked waiter queue. `Some(n)`: the queue never holds
    /// more than `n` parked waiters, and a caller that cannot be admitted
    /// immediately and finds the queue full is refused at once with
    /// [`AcquireError::Overloaded`] (no ticket, no capacity, no rate
    /// budget). `Some(0)` never parks. Leave it unset (`None`, the
    /// default) for the unbounded queue.
    pub fn max_waiters(mut self, value: usize) -> Self {
        self.max_waiters = Some(value);
        self
    }

    /// Enforcement mode (R6). [`Mode::Shadow`] admits every request
    /// immediately without enforcing — never parks, never sheds, never
    /// times out — while still tracking the lease and recording the rate
    /// token. The default is [`Mode::Enforce`].
    pub fn mode(mut self, value: Mode) -> Self {
        self.mode = value;
        self
    }

    /// Fraction of admissions enforcement applies to, in permille (R6).
    /// Must be `0..=1000` (default `1000` = every admission); an
    /// out-of-range value is rejected by [`Builder::try_build`] (and
    /// [`Builder::build`] panics) with a [`ConfigError`] naming
    /// `enforce_permille`. `0` never enforces, `500` enforces every other
    /// admission, evenly spread, via a deterministic sample.
    pub fn enforce_permille(mut self, value: u16) -> Self {
        self.enforce_permille = value;
        self
    }

    /// Declare a named priority class with a reserved share (R8/S2).
    /// Appends to [`Config::classes`]: at most 16 classes, non-empty
    /// unique names, each `reserved_permille` within `0..=1000` and the
    /// sum within 1000 — [`Builder::try_build`] rejects anything else
    /// with [`ConfigError::InvalidClasses`] naming `classes`.
    pub fn class(mut self, spec: ClassSpec) -> Self {
        self.classes.push(spec);
        self
    }

    /// Enable the sample-driven adaptive concurrency limit (R9/S6).
    /// The effective admission limit starts at `max_concurrent` and moves
    /// deterministically with the latencies observed through
    /// [`RateLimiter::observe_latency`]: a latency spike shrinks it per
    /// `limit * min_rtt / short` (floored at `min_concurrency`), stable
    /// samples recover one slot per `increase_every` consecutive
    /// non-queuing samples, up to `max_concurrent`.
    /// [`Builder::try_build`] rejects `min_concurrency` 0 or above
    /// `max_concurrent`, `increase_every` 0 and
    /// `queue_tolerance_permille` above 1000 with
    /// [`ConfigError::InvalidAdaptive`] naming `adaptive`.
    pub fn adaptive(mut self, spec: AdaptiveSpec) -> Self {
        self.adaptive = Some(spec);
        self
    }

    /// Build the config, validating it.
    ///
    /// The builder is the supported path: `Config` literals and `Default`
    /// bypass this validation.
    ///
    /// # Panics
    ///
    /// Panics with an actionable message when the configuration is
    /// degenerate and would produce a silently broken limiter:
    ///
    /// - `max_concurrent(0)` — the pool could never admit a request.
    /// - `slot_ttl(Duration::ZERO)` — every lease would expire at once.
    /// - `rate_window(Duration::ZERO)` — the window would never admit a grant.
    /// - `max_requests_per_minute(0)` — a zero limit can never admit a
    ///   grant, so every acquisition would be refused.
    /// - an absurd `max_requests_per_minute` whose window `VecDeque`
    ///   allocation would abort the process.
    /// - `enforce_permille` outside `0..=1000` — the enforce fraction is a
    ///   permille of admissions; anything else is a configuration mistake.
    /// - a `classes` list that is invalid (R8): more than 16 classes, an
    ///   empty or duplicate name, a `reserved_permille` above 1000, or a
    ///   sum above 1000.
    /// - an `adaptive` spec that is invalid (R9): `min_concurrency` 0 or
    ///   above `max_concurrent`, `increase_every` 0, or
    ///   `queue_tolerance_permille` above 1000.
    ///
    /// Use [`Builder::try_build`] if you prefer a `Result` over a panic.
    pub fn build(self) -> Config {
        match self.try_build() {
            Ok(config) => config,
            Err(err) => panic!("invalid rate limiter configuration: {err}"),
        }
    }

    /// Build the config, returning [`ConfigError`] instead of panicking.
    ///
    /// # Errors
    ///
    /// Returns the same cases [`Builder::build`] panics on, one variant
    /// each: zero `max_concurrent`, zero `slot_ttl`, zero `rate_window`, a
    /// `max_requests_per_minute` of zero (a zero limit can never admit a
    /// grant, so every acquisition would be refused), and an absurd
    /// `max_requests_per_minute` whose window `VecDeque` allocation would
    /// abort the process. Leaving `max_requests_per_minute` unset (`None`)
    /// is valid: it means no rate limit. `enforce_permille` outside
    /// `0..=1000` is rejected with [`ConfigError::EnforcePermilleOutOfRange`],
    /// and an invalid `classes` list (R8) with
    /// [`ConfigError::InvalidClasses`] naming `classes`. An invalid
    /// `adaptive` spec (R9) is rejected with
    /// [`ConfigError::InvalidAdaptive`] naming `adaptive`.
    pub fn try_build(self) -> Result<Config, ConfigError> {
        validate(
            self.max_concurrent,
            self.slot_ttl,
            self.max_requests_per_minute,
            self.rate_window,
            self.enforce_permille,
            &self.classes,
            self.adaptive.as_ref(),
        )?;
        Ok(Config {
            max_concurrent: self.max_concurrent,
            slot_ttl: self.slot_ttl,
            max_requests_per_minute: self.max_requests_per_minute,
            rate_window: self.rate_window,
            max_waiters: self.max_waiters,
            mode: self.mode,
            enforce_permille: self.enforce_permille,
            classes: self.classes,
            adaptive: self.adaptive,
        })
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            max_concurrent: 5,
            slot_ttl: Duration::from_secs(10),
            max_requests_per_minute: None,
            rate_window: DEFAULT_RATE_WINDOW,
            max_waiters: None,
            mode: Mode::Enforce,
            enforce_permille: 1000,
            classes: Vec::new(),
            adaptive: None,
        }
    }
}

/// Largest `max_requests_per_minute` whose window `VecDeque<Instant>`
/// allocation is guaranteed to fit the platform allocator: capacity bytes
/// (`capacity * size_of::<Instant>()`) must fit `isize`.
pub(crate) fn max_window_capacity() -> usize {
    isize::MAX as usize / std::mem::size_of::<Instant>()
}

fn validate(
    max_concurrent: usize,
    slot_ttl: Duration,
    max_requests_per_minute: Option<usize>,
    rate_window: Duration,
    enforce_permille: u16,
    classes: &[ClassSpec],
    adaptive: Option<&AdaptiveSpec>,
) -> Result<(), ConfigError> {
    if max_concurrent == 0 {
        return Err(ConfigError::ZeroMaxConcurrent);
    }
    if slot_ttl.is_zero() {
        return Err(ConfigError::ZeroSlotTtl);
    }
    if rate_window.is_zero() {
        return Err(ConfigError::ZeroRateWindow);
    }
    if enforce_permille > 1000 {
        return Err(ConfigError::EnforcePermilleOutOfRange {
            value: enforce_permille,
        });
    }
    validate_classes(classes)?;
    validate_adaptive(adaptive, max_concurrent)?;
    if let Some(limit) = max_requests_per_minute {
        if limit == 0 {
            return Err(ConfigError::ZeroMaxRequestsPerMinute);
        }
        let max = max_window_capacity();
        if limit > max {
            return Err(ConfigError::MaxRequestsPerMinuteTooLarge { value: limit, max });
        }
    }
    Ok(())
}

/// Largest number of named priority classes the pool accepts (R8/S2).
const MAX_CLASSES: usize = 16;

/// R8/S2 class validation: at most [`MAX_CLASSES`] classes, non-empty
/// unique names, each `reserved_permille` within `0..=1000`, and the sum
/// of the shares within 1000. Every rejection is a
/// [`ConfigError::InvalidClasses`] whose `Display` names `classes`.
fn validate_classes(classes: &[ClassSpec]) -> Result<(), ConfigError> {
    if classes.len() > MAX_CLASSES {
        return Err(ConfigError::InvalidClasses {
            reason: format!(
                "more than {MAX_CLASSES} classes (got {}): the class table is bounded",
                classes.len()
            ),
        });
    }
    let mut sum: u32 = 0;
    for (index, spec) in classes.iter().enumerate() {
        if spec.name.is_empty() {
            return Err(ConfigError::InvalidClasses {
                reason: format!("the class at index {index} has an empty name"),
            });
        }
        if classes[..index].iter().any(|other| other.name == spec.name) {
            return Err(ConfigError::InvalidClasses {
                reason: format!("duplicate class name {:?}", spec.name),
            });
        }
        if spec.reserved_permille > 1000 {
            return Err(ConfigError::InvalidClasses {
                reason: format!(
                    "class {:?} reserves {} per mille, above 1000",
                    spec.name, spec.reserved_permille
                ),
            });
        }
        sum += u32::from(spec.reserved_permille);
    }
    if sum > 1000 {
        return Err(ConfigError::InvalidClasses {
            reason: format!("the sum of reserved_permille is {sum}, above 1000"),
        });
    }
    Ok(())
}

/// R9/S6 adaptive validation: `min_concurrency` at least 1 and not above
/// `max_concurrent`, `increase_every` at least 1, and
/// `queue_tolerance_permille` within `0..=1000`. Every rejection is a
/// [`ConfigError::InvalidAdaptive`] whose `Display` names `adaptive`.
fn validate_adaptive(
    adaptive: Option<&AdaptiveSpec>,
    max_concurrent: usize,
) -> Result<(), ConfigError> {
    let Some(spec) = adaptive else {
        return Ok(());
    };
    if spec.min_concurrency == 0 {
        return Err(ConfigError::InvalidAdaptive {
            reason: "min_concurrency must be at least 1 (got 0): the adaptive \
                     floor could never admit a request"
                .to_string(),
        });
    }
    if spec.min_concurrency > max_concurrent {
        return Err(ConfigError::InvalidAdaptive {
            reason: format!(
                "min_concurrency {} is above max_concurrent {max_concurrent}: \
                 the adaptive floor cannot exceed the configured limit",
                spec.min_concurrency
            ),
        });
    }
    if spec.increase_every == 0 {
        return Err(ConfigError::InvalidAdaptive {
            reason: "increase_every must be at least 1 (got 0): the limit \
                     would never recover"
                .to_string(),
        });
    }
    if spec.queue_tolerance_permille > 1000 {
        return Err(ConfigError::InvalidAdaptive {
            reason: format!(
                "queue_tolerance_permille {} is above 1000: the queue \
                 tolerance is a permille of the floor latency",
                spec.queue_tolerance_permille
            ),
        });
    }
    Ok(())
}

/// Error returned by [`Builder::try_build`] for degenerate configuration
/// values that [`Builder::build`] would panic on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// `max_concurrent` was zero: the pool could never admit a request.
    ZeroMaxConcurrent,
    /// `slot_ttl` was zero: every lease would expire before it could be used.
    ZeroSlotTtl,
    /// `rate_window` was zero: the RPM window would never admit a grant.
    ZeroRateWindow,
    /// `max_requests_per_minute` was `Some(0)`: a zero limit can never admit
    /// a grant, so every acquisition would be refused. `None` (no rate
    /// limit) remains valid.
    ZeroMaxRequestsPerMinute,
    /// `max_requests_per_minute` is large enough that the window's
    /// `VecDeque` allocation would abort the process.
    MaxRequestsPerMinuteTooLarge {
        /// The rejected value.
        value: usize,
        /// The largest value that fits the allocator's size limit.
        max: usize,
    },
    /// `enforce_permille` was outside `0..=1000` (R6): the enforce
    /// fraction is a permille of admissions, so a value above 1000 is a
    /// configuration mistake.
    EnforcePermilleOutOfRange {
        /// The rejected value.
        value: u16,
    },
    /// `max_keys` was zero (R1): the keyed table would hold no keys at all.
    ZeroMaxKeys,
    /// `idle_ttl` was zero (R1): every key would be idle the instant it was
    /// created, so the keyed table could never hold a key long enough to use.
    ZeroIdleTtl,
    /// The `classes` configuration was rejected (R8/S2): more than 16
    /// classes, an empty or duplicate name, a `reserved_permille` above
    /// 1000, or a sum above 1000. `reason` says which; the `Display` names
    /// `classes`.
    InvalidClasses {
        /// Why the class configuration was rejected.
        reason: String,
    },
    /// The `adaptive` configuration was rejected (R9/S6): `min_concurrency`
    /// 0 or above `max_concurrent`, `increase_every` 0, or
    /// `queue_tolerance_permille` above 1000. `reason` says which; the
    /// `Display` names `adaptive`.
    InvalidAdaptive {
        /// Why the adaptive configuration was rejected.
        reason: String,
    },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::ZeroMaxConcurrent => write!(
                f,
                "max_concurrent must be at least 1 (got 0): the pool would never admit a request"
            ),
            ConfigError::ZeroSlotTtl => write!(
                f,
                "slot_ttl must be greater than zero (got 0): every lease would expire at once"
            ),
            ConfigError::ZeroRateWindow => write!(
                f,
                "rate_window must be greater than zero (got 0): the window would never admit a grant"
            ),
            ConfigError::ZeroMaxRequestsPerMinute => write!(
                f,
                "max_requests_per_minute must be at least 1 (got Some(0)): a zero limit can never \
                 admit a grant, so every acquisition would be refused; omit it to disable rate \
                 limiting instead"
            ),
            ConfigError::MaxRequestsPerMinuteTooLarge { value, max } => write!(
                f,
                "max_requests_per_minute of {value} would abort the window allocation; use at most {max}"
            ),
            ConfigError::EnforcePermilleOutOfRange { value } => write!(
                f,
                "enforce_permille must be within 0..=1000 (got {value}): \
                 the enforce fraction is a permille of admissions — \
                 1000 enforces every admission, 0 never enforces"
            ),
            ConfigError::ZeroMaxKeys => write!(
                f,
                "max_keys must be at least 1 (got 0): the keyed table would hold no keys"
            ),
            ConfigError::ZeroIdleTtl => write!(
                f,
                "idle_ttl must be greater than zero (got 0): every key would be idle \
                 the instant it was created"
            ),
            ConfigError::InvalidClasses { reason } => write!(
                f,
                "invalid rate limiter classes configuration: {reason}"
            ),
            ConfigError::InvalidAdaptive { reason } => write!(
                f,
                "invalid rate limiter adaptive configuration: {reason}"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Error returned when the rate limiter is exhausted.
#[derive(Debug)]
pub struct ExhaustedError;

impl std::fmt::Display for ExhaustedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limit exhausted")
    }
}

impl std::error::Error for ExhaustedError {}

/// Which bound an [`OverloadedError`] refusal came from.
///
/// Both kinds refuse at once — no ticket, no capacity, no rate budget — but
/// the bound that was hit (and the wording that explains it) differs: a
/// full waiter queue versus a full keyed table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverloadKind {
    /// The bounded waiter queue (`Config::max_waiters`) is full: the bound
    /// carried by [`OverloadedError::bound`] is the configured `max_waiters`.
    WaitQueue,
    /// A [`KeyedRateLimiter`]'s key table is full of live keys
    /// (`KeyedOptions::max_keys`): no idle key could be evicted to make
    /// room, and the bound carried by [`OverloadedError::bound`] is the
    /// configured `max_keys`.
    KeyTable,
}

/// Error returned when a bounded waiter queue is full and a caller that
/// cannot be admitted immediately is refused at once, or when a keyed
/// table is full of live entries and a new key is refused at once.
///
/// The refusal takes no ticket, no capacity and no rate budget: the caller
/// is shed before it ever joins the queue. Unreachable while
/// [`Config::max_waiters`] is `None` (the unbounded default) for the queue
/// case; the keyed case ([`KeyedRateLimiter`]) is refused whenever the
/// table holds `max_keys` live entries.
///
/// Build one with [`OverloadedError::wait_queue_full`] or
/// [`OverloadedError::key_table_full`]; [`OverloadKind`] says which bound
/// was hit and [`OverloadedError::bound`] carries its configured value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverloadedError {
    /// Which bound was hit: the wait queue or the keyed table.
    pub kind: OverloadKind,
    /// The configured bound that was hit: `Config::max_waiters` for
    /// [`OverloadKind::WaitQueue`], `KeyedOptions::max_keys` for
    /// [`OverloadKind::KeyTable`].
    pub bound: usize,
}

impl OverloadedError {
    /// The bounded waiter queue (`Config::max_waiters`) is full:
    /// `max_waiters` parked waiters filled the queue and this caller was
    /// refused at once.
    pub fn wait_queue_full(max_waiters: usize) -> Self {
        Self {
            kind: OverloadKind::WaitQueue,
            bound: max_waiters,
        }
    }

    /// A keyed table (`KeyedOptions::max_keys`) is full of live keys: no
    /// idle key could be evicted to make room, and the new key was refused
    /// at once without being allocated.
    pub fn key_table_full(max_keys: usize) -> Self {
        Self {
            kind: OverloadKind::KeyTable,
            bound: max_keys,
        }
    }
}

impl std::fmt::Display for OverloadedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            OverloadKind::WaitQueue => write!(
                f,
                "rate limiter overloaded: the wait queue is full ({} waiters parked, \
                 max_waiters={}); the request was refused without a ticket, capacity \
                 or rate token",
                self.bound, self.bound
            ),
            OverloadKind::KeyTable => write!(
                f,
                "rate limiter overloaded: the key table is full ({} live keys, \
                 max_keys={}); the request was refused without a ticket, capacity \
                 or rate token",
                self.bound, self.bound
            ),
        }
    }
}

impl std::error::Error for OverloadedError {}

/// The error contract of the blocking acquire paths
/// ([`RateLimiter::acquire`] / [`RateLimiter::try_acquire_for`]).
#[derive(Debug)]
pub enum AcquireError {
    /// The configuration can never admit a request (degenerate zero-limit
    /// setup). Unreachable through a validated builder; never a hang.
    Exhausted(ExhaustedError),
    /// The bounded waiter queue (`Config::max_waiters`) is full, or a
    /// [`KeyedRateLimiter`]'s key table is full of live entries: the caller
    /// is refused at once, with no ticket, capacity or rate budget spent.
    Overloaded(OverloadedError),
    /// A bounded acquire (`try_acquire_for`) gave up before a slot was
    /// granted; it consumed no rate token.
    TimedOut(AcquireTimeout),
    /// The requested weighted cost exceeds the RPM limit (R2/S3): the grant
    /// could never be admitted, so it is refused at once — never parked,
    /// never timed out, nothing spent (no ticket, no capacity, no rate
    /// token). A waiter already parked when a runtime RPM lowering
    /// ([`RateLimiter::set_max_requests_per_minute`]) or a runtime enable
    /// put its cost above the limit retires with this error too — promptly,
    /// no debit, no stale ticket. Unreachable while RPM limiting is off
    /// (any cost is then accepted) and while the configuration is
    /// degenerate (`Exhausted` comes first there).
    CostTooLarge(CostTooLargeError),
    /// The acquire named a class the limiter was not configured with
    /// (R8/S5): refused at once — never parked, never timed out, nothing
    /// spent (no ticket, no capacity, no rate token). The name the caller
    /// asked for is carried in [`UnknownClassError::class`].
    UnknownClass(UnknownClassError),
}

impl std::fmt::Display for AcquireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcquireError::Exhausted(err) => err.fmt(f),
            AcquireError::Overloaded(err) => err.fmt(f),
            AcquireError::TimedOut(err) => err.fmt(f),
            AcquireError::CostTooLarge(err) => err.fmt(f),
            AcquireError::UnknownClass(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for AcquireError {}

/// Error returned when a bounded acquire gives up before a slot is granted.
///
/// Giving up never consumes a rate token: a token is recorded only when a
/// request is actually admitted.
#[derive(Debug)]
pub struct AcquireTimeout;

impl std::fmt::Display for AcquireTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "acquisition timed out before a slot was granted")
    }
}

impl std::error::Error for AcquireTimeout {}

/// Error returned when a weighted cost acquire requests a cost the
/// configured RPM limit can never admit ([`AcquireError::CostTooLarge`],
/// R2/S3).
///
/// The refusal is immediate — the caller is never parked and never timed
/// out — and spends nothing: no ticket, no capacity, no rate token. A
/// waiter already parked when a runtime RPM lowering or enable put its cost
/// above the limit retires with this error too (the setter signals exactly
/// those waiters; no debit, no stale ticket). Reachable only while RPM
/// limiting is on (`max_requests_per_minute: Some`, a validated non-zero
/// limit); with RPM limiting off any cost is accepted by capacity alone,
/// and degenerate configurations surface [`ExhaustedError`] instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CostTooLargeError {
    /// The rejected cost — the weighted units the request asked for.
    pub cost: NonZeroU32,
    /// The configured RPM limit: the budget of units per rate window.
    pub limit: usize,
}

impl std::fmt::Display for CostTooLargeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "requested cost {} exceeds the configured rate limit ({} units per \
             window): the grant could never be admitted and was refused without \
             a ticket, capacity or rate token",
            self.cost, self.limit
        )
    }
}

impl std::error::Error for CostTooLargeError {}

/// Error returned when an acquire names a class the limiter was not
/// configured with ([`AcquireError::UnknownClass`], R8/S5).
///
/// The refusal is immediate — the caller is never parked and never timed
/// out — and spends nothing: no ticket, no capacity, no rate token. The
/// name the caller asked for is carried in [`Self::class`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownClassError {
    /// The class name the caller asked for; the limiter has no such class.
    pub class: String,
}

impl std::fmt::Display for UnknownClassError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown rate limiter class {:?}: the limiter was configured with \
             no such class; the request was refused without a ticket, capacity \
             or rate token",
            self.class
        )
    }
}

impl std::error::Error for UnknownClassError {}

/// Point-in-time snapshot of the limiter counters, returned by
/// [`RateLimiter::stats`].
///
/// This is a cheap snapshot, **not** a consistent view: fields are read one
/// at a time (under the pool lock where needed), so a counter can change
/// between two fields. Suitable for dashboards and logs, not for exact
/// invariants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Leases currently held.
    pub active: usize,
    /// Capacity still free (`concurrency_limit - active`, saturating).
    pub available: usize,
    /// The current effective concurrency limit (R9/S8): the adaptive
    /// `limit` when [`Config::adaptive`] is on, otherwise
    /// [`Config::max_concurrent`]. Like every other field, a point-in-time
    /// read.
    pub concurrency_limit: usize,
    /// The effective concurrency limit (S4): the configured
    /// [`Config::max_concurrent`], or the value a runtime
    /// [`RateLimiter::set_max_concurrent`] set. Like every other field, a
    /// point-in-time read.
    pub max_concurrent: usize,
    /// Callers currently blocked inside a blocking acquire
    /// (`acquire` / `try_acquire_for`).
    pub waiting: usize,
    /// Cumulative count of reclaimed (zombie) leases. A reclaimed lease is
    /// not proof the underlying request stopped.
    pub expired_total: usize,
    /// Summed weight of the grants still inside the RPM window (R2/S4:
    /// identical to the grant count when every cost is 1); `None` when RPM
    /// limiting is disabled.
    pub rpm_used: Option<usize>,
    /// Rate budget left: the configured limit minus [`Self::rpm_used`]
    /// (saturating, R2/S4); `None` when RPM limiting is disabled.
    pub rpm_remaining: Option<usize>,
    /// The configured RPM limit; `None` when RPM limiting is disabled.
    pub rpm_limit: Option<usize>,
    /// Cumulative count of successful grants from every acquire path
    /// (`acquire`, `try_acquire`, `try_acquire_for`).
    pub admitted_total: u64,
    /// Cumulative count of callers refused at once because the bounded
    /// waiter queue (`Config.max_waiters`) was full: they took no ticket,
    /// no capacity and no rate budget.
    pub shed_total: u64,
    /// Cumulative count of bounded acquires (`try_acquire_for`) that gave
    /// up before a slot was granted. Giving up never consumes a rate token.
    pub timed_out_total: u64,
    /// Cumulative count of shadow admissions (R6: unenforced acquire —
    /// shadow mode, kill switch off, or the `enforce_permille` sample not
    /// selecting the request) whose enforced decision would have refused at
    /// that instant: capacity (`in_use >= max_concurrent`) or the RPM
    /// window already at its limit before the grant. One count per such
    /// admission, never per exhausted resource.
    pub shadow_blocked_total: u64,
    /// Saturating sum, in nanoseconds, of the parked time of waiters that
    /// were later admitted. A waiter that timed out or was shed is not
    /// counted here; neither is a grant admitted without parking.
    pub wait_nanos_total: u64,
    /// Age right now of the head parked waiter: `Some(d)` while at least
    /// one waiter is parked, `None` when the queue is empty. It grows
    /// while the head waits and is `None` again as soon as the queue
    /// drains. Like every other field, it is a point-in-time read.
    pub oldest_wait: Option<Duration>,
}

/// Admission probe for orchestration (R10/S6): what a cost-1
/// [`RateLimiter::try_acquire`] would decide right now, under the acquire
/// paths' precedence.
///
/// The probe is read-only — it consumes no ticket, no capacity and no rate
/// budget — and reports the **enforced** decision: shadow mode and the kill
/// switch are the documented exception to enforcement and the probe does not
/// reproduce them (nor the per-acquire `enforce_permille` sample, which
/// consumes the sequence counter). [`RateLimiter::try_acquire`] remains the
/// authoritative non-blocking reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// A cost-1 `try_acquire` would be granted right now.
    Ready,
    /// Capacity or parked waiters block admission; the release time is
    /// unknown.
    Busy,
    /// Capacity is free and no waiter is parked, but the rate budget blocks
    /// admission; the duration is when a cost-1 grant becomes admissible
    /// (the exact earliest slide edge of the window).
    RateLimited { retry_after: Duration },
}

/// Rate-limit snapshot for headers (R5/S7): the cheap view of the RPM
/// window, returned by [`RateLimiter::rate_limit_snapshot`] (`None` when RPM
/// limiting is off). Like [`Stats`], a snapshot and not a consistent view:
/// the fields are read under separate window locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    /// The configured RPM limit: the budget of units per window.
    pub limit: usize,
    /// The length of the rate window.
    pub window: Duration,
    /// Rate budget left: the limit minus the summed weight of the grants
    /// still inside the window (saturating).
    pub remaining: usize,
    /// Time until the earliest grant leaves the window (a new unit frees);
    /// `None` when the window holds no grant.
    pub reset_after: Option<Duration>,
}

/// A rate limiter with bounded concurrency, lazy TTL reclamation, and strict
/// FIFO admission.
///
/// Thread-safe: it can be cloned (each clone shares the same internal
/// state) and passed across threads. `RateLimiter` is `Send + Sync` (see
/// the compile-time assertion in this module).
///
/// Blocking acquires admit waiters strictly in ticket order; `try_acquire`
/// never takes capacity while a waiter is parked (see the fairness note in
/// the crate docs).
#[derive(Clone)]
pub struct RateLimiter {
    semaphore: semaphore::Semaphore,
}

impl std::fmt::Debug for RateLimiter {
    /// Renders a live [`Stats`] snapshot of the shared pool state.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimiter")
            .field("stats", &self.stats())
            .finish()
    }
}

impl RateLimiter {
    /// Create a new rate limiter with the given configuration, reading its
    /// time through the system monotonic clock ([`SystemClock`],
    /// `Instant::now` — the default, byte-identical to the pre-clock
    /// behaviour).
    pub fn new(config: Config) -> Self {
        let rpm = config
            .max_requests_per_minute
            .map(|limit| window::SlidingWindow::new(limit, config.rate_window));
        Self {
            semaphore: semaphore::Semaphore::new(
                config.max_concurrent,
                config.slot_ttl,
                rpm,
                config.rate_window,
                config.max_waiters,
                config.mode,
                config.enforce_permille,
                config.classes,
                config.adaptive,
            ),
        }
    }

    /// Create a new rate limiter with the given configuration and an
    /// injectable monotonic clock (S4/T2, mirroring the Go bucket's
    /// `NewWithClock`): every timing decision — lease TTL deadlines, the
    /// RPM window's prune and slide edges, the waiter-queue ages — reads
    /// `clock` instead of `Instant::now`. Pass a
    /// [`clock::test_clock::FakeClock`] to make the timing behavior
    /// deterministic without real-clock sleeps.
    ///
    /// Note: the blocking acquire paths park on a `Condvar` whose wait is
    /// real time — a fake clock makes the timing *decisions* deterministic
    /// but cannot wake a parked waiter on demand (see the `clock` module
    /// docs).
    pub fn new_with_clock(config: Config, clock: Arc<dyn MonoClock>) -> Self {
        let rpm = config
            .max_requests_per_minute
            .map(|limit| window::SlidingWindow::new(limit, config.rate_window));
        Self {
            semaphore: semaphore::Semaphore::with_clock(
                config.max_concurrent,
                config.slot_ttl,
                rpm,
                config.rate_window,
                config.max_waiters,
                config.mode,
                config.enforce_permille,
                config.classes,
                config.adaptive,
                clock,
            ),
        }
    }

    /// Resolve a class name to its tier index, or refuse with
    /// [`AcquireError::UnknownClass`] carrying the name (R8/S5). The
    /// refusal happens before any pool state is touched: an unknown class
    /// never parks, never times out and spends nothing.
    fn class_tier(&self, class: &str) -> Result<usize, AcquireError> {
        self.semaphore.class_tier(class).ok_or_else(|| {
            AcquireError::UnknownClass(UnknownClassError {
                class: class.to_string(),
            })
        })
    }

    /// Runtime kill switch (R6, S8): initially `true`.
    ///
    /// `set_enforced(false)` sends every later acquire down the shadow
    /// path — admitted immediately, never parked, shed or timed out, still
    /// tracked and still rate-tokened. `set_enforced(true)` restores
    /// enforcement, subject to the configured [`Mode`] and
    /// [`Config::enforce_permille`] sample. Atomic and lock-free: it never
    /// blocks an in-flight acquire, and waiters already parked keep their
    /// bounded park.
    pub fn set_enforced(&self, enforced: bool) {
        self.semaphore.set_enforced(enforced);
    }

    /// The runtime kill switch state (R6, S8): `true` while enforcement is
    /// switched on (the initial state). Independent of [`Mode`] and of the
    /// `enforce_permille` sample — it reports the switch, not the effective
    /// decision of any particular acquire.
    pub fn is_enforced(&self) -> bool {
        self.semaphore.is_enforced()
    }

    /// Feed one observed request latency into the adaptive controller
    /// (R9/S7). The first sample seeds the estimators (`short`, `long`
    /// and `min_rtt`) and keeps the limit; every later sample updates them
    /// and moves the admission limit deterministically — a latency spike
    /// (short EWMA above `min_rtt` plus the queue tolerance) shrinks it
    /// per `limit * min_rtt / short`, floored at `min_concurrency`; stable
    /// samples recover one slot per `increase_every` consecutive
    /// non-queuing samples, up to `max_concurrent`, signalling exactly the
    /// parked waiters the recovered capacity admits. No wall clock: the
    /// samples drive the controller, so the behaviour is fully
    /// deterministic. With adaptive off ([`Config::adaptive`] is `None`)
    /// this is a cheap no-op.
    pub fn observe_latency(&self, latency: Duration) {
        self.semaphore.observe_latency(latency)
    }

    /// The current effective concurrency limit (R9/S7-S8): the adaptive
    /// `limit` when [`Config::adaptive`] is on, otherwise
    /// [`Config::max_concurrent`]. Enforced admission parks at
    /// `in_use == limit`; the limit never exceeds `max_concurrent`, so
    /// `in_use <= max_concurrent` still holds in enforced mode.
    pub fn effective_concurrency(&self) -> usize {
        self.semaphore.effective_concurrency()
    }

    /// Runtime concurrency limit setter (S4): change the effective
    /// [`Config::max_concurrent`] at runtime — the adaptive-control surface
    /// next to the [`RateLimiter::set_enforced`] kill switch.
    ///
    /// Validation mirrors the builder: `0` is rejected with
    /// [`ConfigError::ZeroMaxConcurrent`] and nothing changes. Lowering the
    /// limit never orphans in-flight leases — they keep full lease semantics
    /// (generation-guarded drop, [`Slot::extend`], TTL reclaim) and the
    /// pool simply stops admitting new leases until `in_use` falls below
    /// the new limit (`available` saturates to 0). Raising it signals
    /// exactly the parked waiters the new capacity admits. Priority-class
    /// reserves (R8) are recomputed from the effective limit. With
    /// [`Config::adaptive`] configured, the adaptive limit is kept inside
    /// `[min(min_concurrency, value), value]` (S13): the floor never
    /// exceeds the new max, the limit never exceeds `max_concurrent`, and
    /// raising the max back restores the floor. The effective
    /// limit is observable through [`Stats::max_concurrent`].
    pub fn set_max_concurrent(&self, value: usize) -> Result<(), ConfigError> {
        self.semaphore.set_max_concurrent(value)
    }

    /// Runtime RPM limit setter (S4): change the effective
    /// [`Config::max_requests_per_minute`] at runtime, or disable RPM
    /// limiting entirely with `None` — the adaptive-control surface next to
    /// the [`RateLimiter::set_enforced`] kill switch.
    ///
    /// Validation mirrors the builder: `Some(0)` is rejected with
    /// [`ConfigError::ZeroMaxRequestsPerMinute`] and an absurd limit with
    /// [`ConfigError::MaxRequestsPerMinuteTooLarge`]; nothing changes on
    /// rejection. The grants already inside the window are kept: a lowered
    /// limit makes the window full for further grants until they slide out,
    /// a raised one admits immediately and signals the parked waiters the
    /// new budget admits. A lowered (or newly enabled) limit below a parked
    /// waiter's weighted cost retires that waiter promptly with
    /// [`AcquireError::CostTooLarge`] — the setter signals exactly those
    /// waiters (a raise or an unchanged limit never does), no debit, no
    /// stale ticket. `None` → `Some` enables RPM limiting with a fresh
    /// window; `Some` → `None` disables it (any cost is then accepted by
    /// capacity alone). The effective limit is observable through
    /// [`Stats::rpm_limit`] and [`RateLimiter::rate_limit_snapshot`].
    pub fn set_max_requests_per_minute(&self, value: Option<usize>) -> Result<(), ConfigError> {
        self.semaphore.set_max_requests_per_minute(value)
    }

    /// Acquire a slot of cost 1. Blocks until one is available, in strict
    /// ticket order (FIFO): this waiter may admit only while it holds the
    /// lowest outstanding ticket and both capacity and rate budget allow.
    ///
    /// With a bounded queue ([`Config::max_waiters`]), a caller that cannot
    /// be admitted immediately and finds the parked queue full is refused
    /// at once with [`AcquireError::Overloaded`] — no ticket, no capacity,
    /// no rate budget. A degenerate zero-limit configuration still surfaces
    /// [`AcquireError::Exhausted`], never a hang.
    ///
    /// An acquire whose effective enforcement decision is not enforced
    /// (R6: [`Mode::Shadow`], the kill switch off, or the
    /// [`Config::enforce_permille`] sample not selecting it) is admitted
    /// immediately instead — never parked, shed or timed out (see the
    /// crate docs).
    pub fn acquire(&self) -> Result<Slot, AcquireError> {
        self.semaphore.acquire(cost_one())
    }

    /// Acquire a slot of weighted `cost` units (R2/S3). Blocks until the
    /// grant is admissible — free capacity and a rate budget that fits the
    /// cost — in strict ticket order (FIFO): this waiter may admit only
    /// while it holds the lowest outstanding ticket and both capacity and
    /// the budget fit its cost. A head waiter whose cost does not fit holds
    /// the head position and always wakes and admits at a finite slide edge
    /// (no deadlock, no lost wakeup).
    ///
    /// A cost larger than the configured RPM limit can never be admitted:
    /// with RPM limiting on it is refused at once with
    /// [`AcquireError::CostTooLarge`] — never parked, never timed out, no
    /// capacity or rate token spent (shadow mode included). With RPM
    /// limiting off any cost is accepted by capacity alone.
    pub fn acquire_cost(&self, cost: NonZeroU32) -> Result<Slot, AcquireError> {
        self.semaphore.acquire(cost)
    }

    /// Try to acquire a slot of cost 1 without blocking. Refuses while any
    /// waiter is parked in [`RateLimiter::acquire`] /
    /// [`RateLimiter::try_acquire_for`] — it returns `None` ("would block")
    /// instead of taking capacity, so it can never barge ahead of or starve
    /// a parked waiter.
    ///
    /// The anti-barge rule protects enforced fairness: with enforcement off
    /// (R6 shadow path) there is no fairness left to protect, so an
    /// unenforced acquire is admitted immediately even with waiters parked.
    pub fn try_acquire(&self) -> Option<Slot> {
        self.semaphore.try_acquire(cost_one())
    }

    /// Try to acquire a slot of weighted `cost` units (R2/S3) without
    /// blocking. Same anti-barge rule as [`RateLimiter::try_acquire`]: it
    /// returns `None` ("would block") while any waiter is parked.
    ///
    /// A cost larger than the configured RPM limit can never be admitted:
    /// with RPM limiting on it is refused at once as `None` — never parks,
    /// spends nothing — exactly like any other non-admissible cost (this
    /// path reports refusals as `None`; the [`AcquireError::CostTooLarge`]
    /// detail is carried by [`RateLimiter::acquire_cost`] /
    /// [`RateLimiter::try_acquire_for_cost`]). With RPM limiting off any
    /// cost is accepted by capacity alone.
    pub fn try_acquire_cost(&self, cost: NonZeroU32) -> Option<Slot> {
        self.semaphore.try_acquire(cost)
    }

    /// Acquire a slot of cost 1, blocking at most `timeout`, in strict
    /// ticket order.
    ///
    /// The timeout is measured on the monotonic clock and covers waiting for
    /// BOTH capacity and the rate budget. Giving up returns
    /// [`AcquireError::TimedOut`], never consumes a rate token, and retires
    /// the waiter's ticket without leaking or stalling the queue. With a
    /// bounded queue ([`Config::max_waiters`]), a caller that cannot be
    /// admitted immediately and finds the parked queue full is refused at
    /// once with [`AcquireError::Overloaded`] instead of parking.
    ///
    /// An acquire whose effective enforcement decision is not enforced (R6)
    /// is admitted immediately regardless of the timeout — an unenforced
    /// acquire never times out.
    pub fn try_acquire_for(&self, timeout: Duration) -> Result<Slot, AcquireError> {
        self.semaphore.acquire_for(timeout, cost_one())
    }

    /// Acquire a slot of weighted `cost` units (R2/S3), blocking at most
    /// `timeout`, in strict ticket order.
    ///
    /// The timeout covers waiting for BOTH capacity and a rate budget that
    /// fits the cost. Giving up returns [`AcquireError::TimedOut`] and
    /// spends nothing (no token, no capacity). A cost larger than the
    /// configured RPM limit is refused at once with
    /// [`AcquireError::CostTooLarge`] — never parked, never timed out, no
    /// capacity or rate token spent. With RPM limiting off any cost is
    /// accepted by capacity alone.
    pub fn try_acquire_for_cost(
        &self,
        timeout: Duration,
        cost: NonZeroU32,
    ) -> Result<Slot, AcquireError> {
        self.semaphore.acquire_for(timeout, cost)
    }

    /// Acquire a slot of cost 1 for a named priority class (R8/S5). Blocks
    /// until the grant is admissible — free capacity, the class rule and
    /// the rate budget — in the class-aware ticket order: a waiter blocked
    /// only by its own class's share is skipped by later admissible
    /// waiters (their arrival order preserved among them), while a waiter
    /// blocked by total capacity or by the rate budget still holds the head
    /// position exactly as before.
    ///
    /// An unknown class name is refused at once with
    /// [`AcquireError::UnknownClass`] carrying the name — never parked,
    /// never timed out, nothing spent.
    pub fn acquire_class(&self, class: &str) -> Result<Slot, AcquireError> {
        let tier = self.class_tier(class)?;
        self.semaphore.acquire_class(tier, cost_one())
    }

    /// Try to acquire a slot of cost 1 for a named priority class (R8/S5)
    /// without blocking. Same anti-barge rule as [`RateLimiter::try_acquire`]:
    /// it returns `None` ("would block") while any waiter is parked.
    ///
    /// An unknown class name is refused at once as `None` — this path's
    /// contract is `Option<Slot>`: no slot, no wait, nothing spent. The
    /// named [`AcquireError::UnknownClass`] detail is carried by
    /// [`RateLimiter::acquire_class`] and
    /// [`RateLimiter::try_acquire_for_class`].
    pub fn try_acquire_class(&self, class: &str) -> Option<Slot> {
        let tier = self.class_tier(class).ok()?;
        self.semaphore.try_acquire_class(tier, cost_one())
    }

    /// Acquire a slot of cost 1 for a named priority class (R8/S5),
    /// blocking at most `timeout`, in the class-aware ticket order.
    ///
    /// The timeout covers waiting for capacity, the class rule and the rate
    /// budget. Giving up returns [`AcquireError::TimedOut`] and spends
    /// nothing. An unknown class name is refused at once with
    /// [`AcquireError::UnknownClass`] carrying the name — the timeout never
    /// elapses, nothing spent.
    pub fn try_acquire_for_class(
        &self,
        class: &str,
        timeout: Duration,
    ) -> Result<Slot, AcquireError> {
        let tier = self.class_tier(class)?;
        self.semaphore.acquire_for_class(tier, timeout, cost_one())
    }

    /// Manually trigger a reclaim cycle. Returns the number of leases
    /// reclaimed.
    ///
    /// A reclaimed lease is **not** proof that the underlying request
    /// stopped: reclaim frees *logical* capacity only, and the caller
    /// remains responsible for the real timeout of its HTTP request (see
    /// the crate docs).
    pub fn reclaim(&self) -> usize {
        self.semaphore.reclaim_expired()
    }

    /// Count expired leases without reclaiming.
    pub fn count_expired(&self) -> usize {
        self.semaphore.count_expired()
    }

    /// Snapshot of the limiter counters (active, available, waiting,
    /// expired leases, RPM usage, admitted/shed/timed-out/shadow-blocked
    /// totals, wait nanoseconds, head-waiter age). Cheap and lock-free
    /// beyond the existing locks; a snapshot, not a consistent view (see
    /// [`Stats`]).
    pub fn stats(&self) -> Stats {
        self.semaphore.stats()
    }

    /// Admission probe for orchestration (R10/S6): what a cost-1
    /// [`RateLimiter::try_acquire`] would decide right now, under the
    /// acquire paths' precedence — parked waiters, full capacity or the
    /// class rule refusing the shared tier are [`Admission::Busy`]; an
    /// exhausted rate budget is [`Admission::RateLimited`] with the exact
    /// earliest slide edge for a cost-1 grant; otherwise
    /// [`Admission::Ready`].
    ///
    /// Read-only: it consumes no ticket, no capacity and no rate budget, and
    /// takes the pool lock briefly. It reports the **enforced** decision —
    /// shadow mode and the kill switch are the documented exception to
    /// enforcement and the probe does not reproduce them — and `try_acquire()`
    /// remains the authoritative non-blocking reservation.
    pub fn admission(&self) -> Admission {
        self.semaphore.admission()
    }

    /// Rate-limit snapshot for headers (R5/S7): the cheap view of the RPM
    /// window — limit, window length, remaining budget (saturating) and the
    /// time until the earliest grant leaves it (`None` when the window holds
    /// no grant). `None` when RPM limiting is off. A snapshot, not a
    /// consistent view, like [`Stats`].
    pub fn rate_limit_snapshot(&self) -> Option<RateLimitSnapshot> {
        self.semaphore.rate_limit_snapshot()
    }
}

/// The cost of the existing cost-1 acquire methods (R2/S3: `acquire`,
/// `try_acquire` and `try_acquire_for` are exactly cost 1).
fn cost_one() -> NonZeroU32 {
    NonZeroU32::new(1).expect("1 is a valid NonZeroU32")
}

/// Test-only hooks for the S4 audit hardening tests
/// (`tests/poison_tests.rs`): poison the crate's interior mutexes — the
/// pool lock, the RPM window lock and the keyed table's shard locks — so
/// the `PoisonError::into_inner` recovery tolerance can be pinned at the
/// behavior level.
///
/// **Not a supported API.** Every function here panics by design (the
/// panic while holding the lock IS the poisoning mechanism) and is
/// `#[doc(hidden)]`; the crate itself never calls them. The interior
/// mutexes are private by construction, so these hooks are the only way
/// the integration tests can reach them.
#[doc(hidden)]
pub mod test_support {
    /// Poison the pool state mutex of `rl` (the tolerance in
    /// `src/semaphore.rs`, `Pool::lock_state`). Panics by design.
    pub fn poison_pool_lock(rl: &crate::RateLimiter) -> ! {
        rl.semaphore.poison_pool_lock_for_tests()
    }

    /// Poison the RPM window state mutex of `rl` (the tolerance in
    /// `src/window.rs`, `SlidingWindow::lock`). The window lives behind
    /// the pool lock, so the pool mutex is poisoned too; `rl` must have
    /// RPM limiting configured. Panics by design.
    pub fn poison_window_lock(rl: &crate::RateLimiter) -> ! {
        rl.semaphore.poison_window_lock_for_tests()
    }

    /// Poison the keyed table shard mutex that owns `key` (the tolerance
    /// in `src/keyed.rs`, `lock_shard`). Panics by design.
    pub fn poison_keyed_shard_lock(keyed: &crate::KeyedRateLimiter, key: &str) -> ! {
        keyed.poison_shard_lock_for_tests(key)
    }
}
