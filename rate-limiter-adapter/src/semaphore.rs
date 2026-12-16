//! Core semaphore: bounded slot pool with TTL zombie reclamation and
//! strict FIFO admission.
//!
//! A single `Mutex<PoolState>` guards everything. Capacity is the invariant:
//! at any instant, active leases never exceed `max_concurrent`.
//!
//! - A lease's TTL deadline starts when it is **acquired**, so a lease held
//!   longer than `slot_ttl` is a zombie and reclaim frees its capacity.
//! - A long-running request can renew its lease with [`Slot::extend`] before
//!   the deadline passes, keeping its capacity instead of being reclaimed.
//! - Every lease carries a generation number; a `Slot` dropped or extended
//!   after its lease was already reclaimed is a no-op, so zombie drops can
//!   never resurrect capacity.
//! - Reclaim runs lazily inside acquire paths and manually via
//!   [`crate::RateLimiter::reclaim`]; no background thread is needed.
//!
//! # Fairness: strict FIFO ticket queue
//!
//! Every blocking waiter ([`Pool::acquire_blocking`] /
//! [`Pool::acquire_for`]) takes a monotonically increasing ticket when it
//! starts waiting. A waiter may take capacity only while it holds the lowest
//! outstanding ticket (the head of the queue) **and** both capacity and the
//! rate budget allow. [`Pool::try_acquire`] refuses while any waiter is
//! parked, so it can never barge ahead of the queue. On release, reclaim,
//! admission or retirement, exactly the waiters that could now proceed are
//! signalled — each through its own signal, never a storm and never a wake
//! aimed at the wrong waiter.
//!
//! A head waiter blocked *only* by the rate budget holds the head position
//! (head-of-line): a capacity-ready waiter behind it waits its turn. With
//! weighted costs (R2) the same rule holds per cost: a head waiter whose
//! cost does not fit the remaining budget holds the head position and
//! everything behind it waits — and because every cost is at most the
//! configured limit and grants leave the window at finite instants
//! (`next_admissible_at`), the head always wakes and admits. This cannot
//! deadlock: every parked waiter computes its wake deadline from the same
//! locked state, so the head always wakes and admits when the budget
//! returns.
//!
//! With priority classes configured (R8/S5) one refinement applies: a
//! waiter blocked *only* by its own class's share is skipped by later
//! waiters whose bounds allow (their arrival order preserved among them),
//! while a waiter blocked by total capacity or by the rate budget still
//! holds the head position exactly as above. Single-tier configs (no
//! classes) behave exactly as before: the class rule reduces to the plain
//! capacity check and only the head may admit.
//!
//! # Targeted wakeups: no wake is lost
//!
//! std's `Condvar` cannot signal one chosen waiter out of many sharing one,
//! so an earlier design parked every waiter on one shared condvar and let a
//! woken non-head forward the wake (`notify_one` again) until it reached the
//! head — delivery cost expected O(queue) hops per admission, O(queue²) for
//! a deep queue drained in order.
//!
//! Each parked waiter now registers its own signal (`Arc<Condvar>`) in the
//! ticket queue while it waits, and the entry — signal included — leaves the
//! queue when the waiter admits, times out or is refused. On release, reclaim,
//! admission or retirement, the pool signals exactly the waiters that can
//! proceed — the first `min(queue length, free capacity, remaining rate
//! budget)` entries — each through its own signal. Delivery is O(1) per
//! admission and aimed at the right waiter; no forwarding exists.
//!
//! The liveness property: **no wake can be lost.** Signalling always happens
//! under the state lock, and a waiter rechecks the state under that same lock
//! immediately before parking on its own signal, so a signal sent before the
//! recheck cannot race the park; a signal sent after it finds the waiter
//! parked on its own condvar. Every park additionally carries a bounded
//! timeout — the pool's earliest wake source (a lease deadline or the rate
//! window's slide edge) or the caller's deadline — so even a wake with no
//! event behind it expires on its own. Consequently every state change that
//! could admit someone is delivered (targeted signal or bounded park expiry),
//! and no waiter can remain parked after the queue drains.
//!
//! # Bounded waiter queue
//!
//! [`Pool::max_waiters`] caps the ticket queue: with `Some(n)` at most `n`
//! waiters ever park, and a caller that cannot be admitted immediately and
//! finds the queue full is refused at once with `AcquireError::Overloaded`
//! — before it registers a ticket, so it spends no capacity and no rate
//! budget and leaves the queue length unchanged. `Some(0)` never parks.
//! Configurations that can never admit a request (zero concurrency or zero
//! RPM limit) are exempt from the bound: they keep surfacing
//! `AcquireError::Exhausted`, never `Overloaded`, never a hang.
//!
//! # Shadow mode: the unenforced acquire path
//!
//! Every acquire path first asks the effective enforcement question (R6):
//! mode `Enforce` AND the runtime kill switch on AND the deterministic
//! `enforce_permille` sample selects the request (`sample_admitted`). When
//! the decision is not enforced, `admit_shadow_locked` admits immediately
//! — never parks, never sheds, never times out — while keeping the full
//! lease accounting: the lease carries a TTL deadline and a generation
//! (so reclaim and the generation-guarded drop apply), a rate token is
//! recorded while the RPM window has room, and `shadow_blocked_total`
//! counts the admissions whose enforced decision would have refused at
//! that instant (capacity, the class rule, or the RPM budget already
//! exhausted before the grant). This is the documented exception to
//! `in_use <= max_concurrent`:
//! shadow admissions may exceed it and `available` saturates to 0. The
//! anti-barge rule of `try_acquire` protects enforced fairness; with
//! enforcement off there is none left to protect, so an unenforced
//! `try_acquire` admits immediately even with waiters parked.
//!
//! # Reclamation is not cancellation
//!
//! A reclaimed lease is **not** proof that the underlying request stopped.
//! Reclaim frees *logical* capacity only: the HTTP request behind a zombie
//! lease may still be in flight. Enforcing a real timeout on the request is
//! the caller's responsibility (see the crate docs).

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// R8/S3: the tier index of the shared (unclassified) tier. Named class
/// `i` (declaration order) is tier `1 + i`; `PoolState::tier_reserved` and
/// `PoolState::tier_in_use` are indexed by these.
const TIER_SHARED: usize = 0;

/// A lease on the pool. Dropping it releases the capacity — unless the lease
/// was already reclaimed, in which case the drop is a no-op.
///
/// Thread safety: [`Slot`] is `Send` (it can be moved across threads; the
/// drop that releases the lease runs on whichever thread drops it) and also
/// `Sync` (its `&self` methods — [`Slot::extend`] and `Debug` — take the
/// pool lock briefly and are safe to call from several threads at once).
/// The compile-time assertions in the crate root verify both bounds.
pub struct Slot {
    id: usize,
    generation: u64,
    pool: Arc<Pool>,
}

impl Slot {
    /// Push this slot's TTL deadline forward by `extra`, renewing the lease
    /// while the underlying request is still legitimately running (S5).
    ///
    /// The renewal applies under the same lock and the same generation. On an
    /// already-dropped or already-reclaimed lease (generation mismatch) it is
    /// a no-op and never resurrects capacity. A deadline overflow (pathological
    /// `Duration` arithmetic near `Instant`'s limit) is also a no-op; it never
    /// panics.
    ///
    /// Note: renewing the lease does not cancel anything. If the request is
    /// actually dead, the renewed lease simply holds capacity until its new
    /// deadline passes.
    pub fn extend(&self, extra: Duration) {
        let mut state = Pool::lock_state(&self.pool.state);
        if let Some(Some(lease)) = state.active.get_mut(self.id) {
            if lease.generation == self.generation {
                if let Some(deadline) = lease.deadline.checked_add(extra) {
                    lease.deadline = deadline;
                }
            }
        }
    }
}

impl std::fmt::Debug for Slot {
    /// Renders the lease key and whether the lease is still live in the
    /// pool (generation match). Takes the pool lock briefly; the lock is
    /// poison-tolerant, so formatting never panics on a poisoned mutex.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let in_use = {
            let state = Pool::lock_state(&self.pool.state);
            state
                .active
                .get(self.id)
                .and_then(|slot| slot.as_ref())
                .is_some_and(|lease| lease.generation == self.generation)
        };
        f.debug_struct("Slot")
            .field("id", &self.id)
            .field("generation", &self.generation)
            .field("in_use", &in_use)
            .finish()
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.pool.release(self.id, self.generation);
    }
}

/// An active lease: expiry deadline plus its generation.
struct Lease {
    deadline: Instant,
    generation: u64,
    /// R8/S3: the tier this lease counts against — [`TIER_SHARED`] for the
    /// unclassified tier, `1 + index` for a named class. Every admission
    /// increments its tier's `in_use` for the lease lifetime; release (drop
    /// or reclaim) decrements it exactly once.
    tier: usize,
}

/// A parked waiter: its ticket, the instant it began waiting, whether it
/// actually parked, plus its own signal. The entry lives in the ticket queue
/// from registration until the waiter admits, times out or is refused; while
/// it waits, the pool can signal exactly this waiter through its own condvar
/// — targeted wakeups, no forwarding (see the module docs).
struct Waiter {
    ticket: u64,
    cvar: Arc<Condvar>,
    /// When this waiter began waiting, recorded at registration. Used for
    /// the `oldest_wait` snapshot (the head's age right now); never used
    /// for admission decisions.
    started_waiting_at: Instant,
    /// True once this waiter has parked on its condvar at least once. Only
    /// waiters that actually parked contribute to `wait_nanos_total`; a
    /// waiter registered and admitted immediately (capacity was free) never
    /// parked and contributes zero parked time.
    parked: bool,
    /// R2 weighted cost: the rate-budget units this waiter spends when it
    /// admits. Capacity always costs exactly one slot; the cost gates only
    /// the RPM budget. The pre-cost API (`acquire` / `try_acquire` /
    /// `try_acquire_for`) registers cost 1.
    cost: NonZeroU32,
    /// R8/S5: the tier this waiter acquires for — [`TIER_SHARED`] for the
    /// unclassified tier, `1 + index` for a named class. The class rule of
    /// the admission decision and the skip-a-class-blocked-head fairness
    /// rule are evaluated per waiter tier.
    tier: usize,
}

/// State protected by one mutex.
struct PoolState {
    /// Free slot ids available for reuse.
    free: VecDeque<usize>,
    /// Leases indexed by id; `None` when the id is free or was reclaimed.
    active: Vec<Option<Lease>>,
    /// Number of active leases (invariant: `<= max_concurrent`).
    in_use: usize,
    /// R8/S3: active leases per tier, indexed like `PoolState::tier_reserved`
    /// (`0` = shared, `1 + i` = named class `i`). `in_use` is the total;
    /// every admission increments its tier's counter for the lease
    /// lifetime and every release (drop or reclaim) decrements it exactly
    /// once, so `in_use == tier_in_use.sum()` always holds.
    tier_in_use: Vec<usize>,
    /// R8/S3 + S4: reserved slots per tier — index `0` is the shared
    /// (unclassified) tier's reserve (`max_concurrent.saturating_sub(sum
    /// of the class reserves)`), index `1 + i` is named class `i`'s reserve
    /// (`floor(max_concurrent * reserved_permille / 1000)`). Recomputed
    /// from the effective limit whenever [`Pool::set_max_concurrent`]
    /// changes it (S4), so the class rule always follows the limit.
    tier_reserved: Vec<usize>,
    /// S4 runtime RPM window: `None` when RPM limiting is off (the
    /// configured default, or a runtime `set_max_requests_per_minute(None)`).
    /// Guarded by the same pool lock as everything else; the window's own
    /// limit is atomic inside it, so a limit change is visible immediately.
    rpm: Option<crate::window::SlidingWindow>,
    /// Monotonic lease generation; invalidates stale `Slot` keys.
    next_generation: u64,
    /// Parked waiters (ticket + own signal) in arrival order. Tickets are
    /// handed out monotonically under this same lock, so the queue is always
    /// sorted by ticket and its front is the head waiter — the only waiter
    /// that may admit (strict FIFO). An entry leaves the queue when its
    /// waiter admits, times out or is refused, signal included.
    queue: VecDeque<Waiter>,
    /// Monotonic ticket counter; the next ticket handed to a waiter.
    next_ticket: u64,
}

/// `now + ttl` without panicking on a pathological TTL (near `Duration::MAX`
/// or an `Instant` close to its representable limit): clamp to a horizon no
/// real lease outlives instead.
fn deadline_after(now: Instant, ttl: Duration) -> Instant {
    now.checked_add(ttl).unwrap_or_else(|| {
        now.checked_add(Duration::from_secs(86_400 * 365))
            .unwrap_or(now)
    })
}

/// R8/S3 + S4: reserved slots per tier for an effective `max_concurrent`
/// and the class permille shares: `floor(max_concurrent * permille / 1000)`
/// per class (u128 intermediate, saturating back to usize: no overflow for
/// any hand-built config either), and the shared tier keeps whatever the
/// named classes did not reserve. Used at construction and recomputed by
/// [`Pool::set_max_concurrent`] so the class rule always follows the
/// effective limit.
fn compute_tier_reserved(max_concurrent: usize, class_permille: &[u16]) -> Vec<usize> {
    let class_reserved: Vec<usize> = class_permille
        .iter()
        .map(|&permille| {
            let shares = u128::from(permille) * (max_concurrent as u128) / 1000;
            usize::try_from(shares).unwrap_or(usize::MAX)
        })
        .collect();
    let reserved_sum: usize = class_reserved.iter().sum();
    std::iter::once(max_concurrent.saturating_sub(reserved_sum))
        .chain(class_reserved)
        .collect()
}

/// Internal state shared between the semaphore and all slots.
///
/// The pool holds no self-reference: the `Arc<Pool>` owned by the
/// [`Semaphore`] (and by every `Slot`) is the single ownership path, so
/// an uninitialised pool is unrepresentable and no bootstrap `expect`
/// exists.
struct Pool {
    state: Mutex<PoolState>,
    /// S4 effective concurrency limit: the configured `max_concurrent` or
    /// the value [`Pool::set_max_concurrent`] set. Atomic because
    /// [`Pool::stats`] reads it outside the pool lock; every admission
    /// decision reads it under the lock, so a change takes effect
    /// atomically with respect to admissions.
    max_concurrent: AtomicUsize,
    slot_ttl: Duration,
    /// S4: the configured rate-window length, kept to build a fresh window
    /// when `set_max_requests_per_minute(Some(_))` enables RPM limiting at
    /// runtime on a limiter configured without it.
    rate_window: Duration,
    /// Bound on the parked waiter queue (`None`: unbounded).
    max_waiters: Option<usize>,
    /// True when this pool can never admit a request (zero concurrency or
    /// zero RPM limit): such a configuration surfaces exhaustion instead
    /// of parking or shedding, whatever `max_waiters` says. The S4 runtime
    /// setters reject zero values, so a successful setter call can only
    /// clear a hand-built degenerate config — never create one. Atomic so
    /// the setters can update it through `&self` under the pool lock.
    never_admits: AtomicBool,
    /// R6 enforcement mode: `Shadow` never enforces; every acquire takes
    /// the shadow path (`admit_shadow_locked`).
    mode: crate::Mode,
    /// R6 enforce fraction in permille (`0..=1000`), validated by the
    /// builder; the deterministic sample consumes the sequence counter.
    enforce_permille: u16,
    /// R8/S3 + S4: the class permille shares in declaration order; the
    /// tier reserves are recomputed from these whenever the effective
    /// `max_concurrent` changes (see `PoolState::tier_reserved`).
    class_permille: Vec<u16>,
    /// R8/S5: the named class names, in declaration order; tier `1 + i` is
    /// class `i`.
    class_names: Vec<String>,
    /// R6 runtime kill switch (S8): initially on; off sends every later
    /// acquire down the shadow path. Atomic and lock-free.
    enforced: AtomicBool,
    /// Monotonic sampling counter for the `enforce_permille` sample (S6):
    /// each sampled acquire consumes one step, starting at 0.
    sequence: AtomicU64,
    /// Cumulative count of reclaimed (zombie) leases.
    expired_total: AtomicUsize,
    /// Cumulative count of successful grants from every acquire path
    /// (R7 `Stats.admitted_total`), shadow admissions included.
    admitted_total: AtomicU64,
    /// Cumulative count of callers refused at once because the bounded
    /// waiter queue was full (R7 `Stats.shed_total`).
    shed_total: AtomicU64,
    /// Cumulative count of bounded acquires that gave up before a slot
    /// was granted (R7 `Stats.timed_out_total`).
    timed_out_total: AtomicU64,
    /// Cumulative count of shadow admissions whose enforced decision would
    /// have refused at that instant (R6 `Stats.shadow_blocked_total`).
    shadow_blocked_total: AtomicU64,
    /// Saturating sum of the parked time of waiters that were later
    /// admitted, in nanoseconds (R7 `Stats.wait_nanos_total`).
    wait_nanos_total: AtomicU64,
    /// Callers currently blocked inside a blocking acquire.
    waiting: AtomicUsize,
}

impl Pool {
    // S4 added `rate_window` (the runtime RPM setter builds a fresh window
    // when enabling RPM limiting on a limiter configured without it); the
    // constructor stays a flat parameter list rather than a new struct.
    #[allow(clippy::too_many_arguments)]
    fn new(
        max_concurrent: usize,
        slot_ttl: Duration,
        rpm: Option<crate::window::SlidingWindow>,
        rate_window: Duration,
        max_waiters: Option<usize>,
        mode: crate::Mode,
        enforce_permille: u16,
        classes: Vec<crate::ClassSpec>,
    ) -> Self {
        let never_admits =
            max_concurrent == 0 || rpm.as_ref().is_some_and(|window| window.limit() == 0);
        // R8/S3: reserved shares from the configured limit (S4: recomputed
        // from the effective limit whenever `set_max_concurrent` changes
        // it).
        let class_permille: Vec<u16> = classes.iter().map(|spec| spec.reserved_permille).collect();
        let tier_reserved = compute_tier_reserved(max_concurrent, &class_permille);
        let tier_count = tier_reserved.len();
        let class_names = classes.iter().map(|spec| spec.name.clone()).collect();
        Self {
            state: Mutex::new(PoolState {
                free: VecDeque::new(),
                active: Vec::new(),
                in_use: 0,
                tier_in_use: vec![0; tier_count],
                tier_reserved,
                next_generation: 0,
                queue: VecDeque::new(),
                next_ticket: 0,
                rpm,
            }),
            max_concurrent: AtomicUsize::new(max_concurrent),
            slot_ttl,
            rate_window,
            max_waiters,
            never_admits: AtomicBool::new(never_admits),
            mode,
            enforce_permille,
            class_permille,
            class_names,
            enforced: AtomicBool::new(true),
            sequence: AtomicU64::new(0),
            expired_total: AtomicUsize::new(0),
            admitted_total: AtomicU64::new(0),
            shed_total: AtomicU64::new(0),
            timed_out_total: AtomicU64::new(0),
            shadow_blocked_total: AtomicU64::new(0),
            wait_nanos_total: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
        }
    }

    /// Acquire the pool lock, recovering the guard even if the mutex was
    /// poisoned: one panic while locked must not brick every later call.
    fn lock_state(state: &Mutex<PoolState>) -> MutexGuard<'_, PoolState> {
        state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register this caller at the tail of the ticket queue; returns its
    /// ticket, its own signal and the instant it began waiting. Caller
    /// holds the lock. Tickets are monotonic and handed out under this
    /// lock, so queue order is always ticket order. The queue entry holds
    /// one [`Arc`] to the returned [`Condvar`]; the caller parks on it
    /// until signalled, and the entry (signal included) leaves the queue
    /// when the caller admits, times out or is refused. `cost` is the
    /// R2 weighted rate budget the waiter spends when it admits (the
    /// pre-cost API registers cost 1); `tier` is the R8/S5 tier the waiter
    /// acquires for (shared or a named class).
    fn register_waiter_locked(
        state: &mut PoolState,
        cost: NonZeroU32,
        tier: usize,
    ) -> (u64, Arc<Condvar>, Instant) {
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        let cvar = Arc::new(Condvar::new());
        let started_waiting_at = Instant::now();
        state.queue.push_back(Waiter {
            ticket,
            cvar: Arc::clone(&cvar),
            started_waiting_at,
            parked: false,
            cost,
            tier,
        });
        (ticket, cvar, started_waiting_at)
    }

    /// Remove a waiter's entry — ticket and its own signal — from the queue
    /// (admission, timeout or exhaustion exit). Caller holds the lock. A
    /// retired entry never leaks: the queue shrinks by exactly one and stays
    /// in ticket order, so the queue can neither leak a stale ticket nor
    /// stall behind one.
    fn retire_ticket_locked(state: &mut PoolState, ticket: u64) {
        if let Some(pos) = state.queue.iter().position(|w| w.ticket == ticket) {
            state.queue.remove(pos);
            state.queue.make_contiguous();
        }
    }

    /// Mark this waiter as having parked on its condvar at least once.
    /// Caller holds the lock. Only waiters that actually parked contribute
    /// to `wait_nanos_total`; a waiter registered and admitted immediately
    /// (capacity was free) never parks and contributes zero.
    fn mark_parked_locked(state: &mut PoolState, ticket: u64) {
        if let Some(waiter) = state.queue.iter_mut().find(|w| w.ticket == ticket) {
            waiter.parked = true;
        }
    }

    /// R8/S5: resolve a class name to its tier index (`1 + declaration
    /// index`), or `None` when the limiter has no such class. The refusal
    /// happens before any pool state is touched.
    fn class_tier(&self, name: &str) -> Option<usize> {
        self.class_names
            .iter()
            .position(|n| n == name)
            .map(|i| i + 1)
    }

    /// R8/S4: the admission rule for a tier. With `in_use` total and
    /// `unused_reserved_others` the sum of every other tier's unclaimed
    /// reserve (`Σ_{k ≠ tier} max(0, reserved_k - in_use_k)`), a grant is
    /// admissible only while
    /// `in_use + 1 + unused_reserved_others <= max_concurrent` — a class
    /// may use only the capacity left after protecting every other class's
    /// unclaimed reserve. With no classes configured this reduces to the
    /// plain capacity check (`in_use + 1 <= max_concurrent`), so
    /// single-tier configs behave exactly as before. Caller holds the lock.
    fn class_rule_holds(&self, state: &PoolState, tier: usize) -> bool {
        let mut unused_reserved_others = 0usize;
        for (k, &reserved_k) in state.tier_reserved.iter().enumerate() {
            if k == tier {
                continue;
            }
            unused_reserved_others = unused_reserved_others
                .saturating_add(reserved_k.saturating_sub(state.tier_in_use[k]));
        }
        state
            .in_use
            .saturating_add(1)
            .saturating_add(unused_reserved_others)
            <= self.max_concurrent.load(Ordering::Relaxed)
    }

    /// R8/S5 fairness: whether every waiter queued ahead of `ticket` is
    /// blocked only by its own class's share (skippable), and `ticket` is
    /// still in the queue. A waiter ahead whose class rule holds holds the
    /// head position (capacity- or rate-blocked) and no waiter behind it
    /// may admit. Caller holds the lock.
    fn ahead_all_class_blocked(&self, state: &PoolState, ticket: u64) -> bool {
        for waiter in state.queue.iter() {
            if waiter.ticket == ticket {
                return true;
            }
            if self.class_rule_holds(state, waiter.tier) {
                return false;
            }
        }
        false
    }

    /// Signal exactly the parked waiters that could now proceed — never a
    /// wakeup storm, and never a wake aimed at the wrong waiter. Only the
    /// head of the queue can ever admit, and every admission consumes one
    /// unit of capacity plus the waiter's own R2 weighted cost of rate
    /// budget, in ticket order: signal the waiters in queue order while
    /// both still fit, subtracting each one's cost. A waiter whose cost
    /// does not fit holds the head position (head-of-line) — everything
    /// behind it waits its turn — and each signalled waiter is O(1), no
    /// forwarding. With every cost 1 this signals exactly the first
    /// `min(queue length, free capacity, remaining budget)` entries, as
    /// before. With classes configured (R8/S5) a waiter blocked only by its
    /// own class's share is skipped — later admissible waiters are signalled
    /// instead — while a capacity- or rate-blocked head still holds the
    /// queue. Callers: release, reclaim, admission, retirement, and a lazy
    /// reclaim inside an acquire loop (which may free capacity for the head
    /// even when this caller is not the head). Caller holds the lock.
    fn wake_admissible(&self, state: &PoolState, now: Instant) {
        if state.queue.is_empty() {
            return;
        }
        let mut capacity_left = self
            .max_concurrent
            .load(Ordering::Relaxed)
            .saturating_sub(state.in_use);
        let mut budget_left = match &state.rpm {
            Some(window) => window.remaining(now),
            None => usize::MAX,
        };
        for waiter in state.queue.iter() {
            if capacity_left == 0 {
                break;
            }
            if !self.class_rule_holds(state, waiter.tier) {
                // R8/S5: blocked only by its own class's share — skipped by
                // later admissible waiters; it holds no head position.
                continue;
            }
            let cost = waiter.cost.get() as usize;
            if budget_left < cost {
                // Head-of-line: this waiter's cost does not fit the budget;
                // it holds the head position and no waiter behind it can
                // admit either (strict FIFO).
                break;
            }
            capacity_left -= 1;
            budget_left -= cost;
            waiter.cvar.notify_one();
        }
    }

    /// Reclaim zombie leases (held past their deadline), returning their ids
    /// to the free list so the pool stays bounded. Returns the count.
    /// Caller must hold the lock.
    ///
    /// A reclaimed lease is **not** proof the underlying request stopped:
    /// reclaim frees *logical* capacity only. The caller owns the real
    /// timeout of its HTTP request (S5).
    fn reclaim_expired_locked(state: &mut PoolState, now: Instant) -> usize {
        let mut reclaimed = 0;
        for (id, slot) in state.active.iter_mut().enumerate() {
            if let Some(lease) = slot {
                if lease.deadline <= now {
                    let tier = lease.tier;
                    // R8/S3: the reclaimed lease's tier in_use returns
                    // exactly once (a stale drop after this is a no-op).
                    state.tier_in_use[tier] -= 1;
                    *slot = None;
                    state.free.push_back(id);
                    reclaimed += 1;
                }
            }
        }
        state.in_use -= reclaimed;
        reclaimed
    }

    /// R4 queue bound: refuse a caller that would have to park when the
    /// parked queue is already full — before it registers a ticket, so it
    /// spends no capacity and no rate budget and leaves the queue length
    /// unchanged. Returns the `OverloadedError` to shed with, or `None`
    /// when the caller may proceed (register and park, or admit at once).
    /// Caller must hold the lock.
    ///
    /// "Would have to park" excludes the case where the caller could be
    /// admitted immediately (free capacity and rate budget, empty queue):
    /// that caller registers and admits without parking. Configurations
    /// that can never admit (`never_admits`) are exempt — they surface
    /// exhaustion instead, as before.
    fn shed_if_queue_full_locked(
        &self,
        state: &PoolState,
        now: Instant,
        cost: NonZeroU32,
        tier: usize,
    ) -> Option<crate::OverloadedError> {
        let max_waiters = self.max_waiters?;
        if self.never_admits.load(Ordering::Relaxed) {
            return None;
        }
        // R8/S4: the class rule is part of "can admit now" — a caller the
        // class rule refuses would have to park like any other.
        let can_admit_now = state.in_use < self.max_concurrent.load(Ordering::Relaxed)
            && self.class_rule_holds(state, tier)
            && match &state.rpm {
                Some(window) => window.fits(now, cost.get()),
                None => true,
            };
        // With a non-empty queue the caller must wait its turn (strict
        // FIFO), so it would park; with an empty queue it parks only when
        // capacity or the rate budget does not allow an immediate admit.
        let would_park = !(state.queue.is_empty() && can_admit_now);
        if would_park && state.queue.len() >= max_waiters {
            return Some(crate::OverloadedError::wait_queue_full(max_waiters));
        }
        None
    }

    /// Start a new lease. Caller must hold the lock and have capacity checked
    /// AFTER lazy reclaim. Returns the (id, generation) key for the new Slot.
    fn start_lease_locked(
        state: &mut PoolState,
        ttl: Duration,
        now: Instant,
        tier: usize,
    ) -> (usize, u64) {
        let generation = state.next_generation;
        state.next_generation += 1;
        state.in_use += 1;
        // R8/S3: the admission counts its slot in its tier for the lease
        // lifetime; release (drop or reclaim) decrements it exactly once.
        state.tier_in_use[tier] += 1;
        let lease = Lease {
            deadline: deadline_after(now, ttl),
            generation,
            tier,
        };
        match state.free.pop_front() {
            Some(id) => {
                state.active[id] = Some(lease);
                (id, generation)
            }
            None => {
                let id = state.active.len();
                state.active.push(Some(lease));
                (id, generation)
            }
        }
    }

    /// Release a lease. Stale keys (already reclaimed) are no-ops.
    fn release(&self, id: usize, generation: u64) {
        let mut state = Self::lock_state(&self.state);
        if let Some(lease) = &state.active[id] {
            if lease.generation == generation {
                let tier = lease.tier;
                state.active[id] = None;
                state.in_use -= 1;
                // R8/S3: the tier's in_use returns exactly once.
                state.tier_in_use[tier] -= 1;
                state.free.push_back(id);
                // Signal exactly the waiters that could now proceed — each
                // through its own signal — instead of notifying an
                // arbitrary one on a shared condvar.
                Self::wake_admissible(self, &state, Instant::now());
            }
        }
    }

    /// R6 effective enforcement (S6/S8): mode `Enforce` AND the runtime
    /// kill switch on AND the deterministic sample selects this request.
    /// The sample consumes one step of the monotonic sequence counter only
    /// when mode and switch allow enforcement, so shadow admissions never
    /// disturb the enforced sampling pattern.
    fn enforced_decision(&self) -> bool {
        self.enforced.load(Ordering::Relaxed)
            && self.mode == crate::Mode::Enforce
            && self.sample_admitted()
    }

    /// The deterministic permille sample (S6): with a monotonic sequence
    /// counter `n` starting at 0, the request is enforced when
    /// `floor((n+1)*p/1000) > floor(n*p/1000)` — `p=1000` always, `p=0`
    /// never, `p=500` every other admission (the first admission sees
    /// `n=0`, so the pattern alternates starting unenforced), evenly
    /// spread. u128 arithmetic: no counter value can overflow.
    fn sample_admitted(&self) -> bool {
        let n = u128::from(self.sequence.fetch_add(1, Ordering::Relaxed));
        let p = u128::from(self.enforce_permille);
        (n + 1) * p / 1000 > n * p / 1000
    }

    /// R2/S3: whether this weighted cost can never be admitted — RPM
    /// limiting is on and the cost exceeds the configured limit (the budget
    /// of units per window). Such a grant is refused at once with
    /// `CostTooLargeError`: never parked, never timed out, nothing spent.
    /// Degenerate configurations (`never_admits`: zero concurrency or zero
    /// RPM limit) are excluded — they keep surfacing `Exhausted` (the
    /// phase-1 contract), and through a validated builder a zero limit is
    /// unreachable anyway. RPM limiting off accepts any cost.
    fn cost_too_large_error(
        &self,
        state: &PoolState,
        cost: NonZeroU32,
    ) -> Option<crate::CostTooLargeError> {
        if self.never_admits.load(Ordering::Relaxed) {
            return None;
        }
        let limit = state.rpm.as_ref()?.limit();
        if u64::from(cost.get()) > limit as u64 {
            Some(crate::CostTooLargeError { cost, limit })
        } else {
            None
        }
    }

    /// R6 shadow admission (S7): admit immediately — never parks, never
    /// sheds, never times out. The lease is a full lease (TTL deadline,
    /// generation-guarded drop, lazy reclaim); a weighted rate token is
    /// recorded while the window has room for the cost (the cost-1 rule is
    /// unchanged: a token is recorded while a unit of budget is left). Counts
    /// `shadow_blocked_total` when the enforced decision would have refused
    /// at this instant: capacity already full, the class rule refusing, or
    /// the RPM window without room for the cost — all read before the
    /// grant, one count per admission. R8/S5: the enforced decision
    /// includes the class rule, so a shadow admission it would have refused
    /// counts too.
    ///
    /// Caller holds the lock. This is the documented exception to
    /// `in_use <= max_concurrent`: `in_use` may grow past the limit and
    /// `available` saturates to 0.
    fn admit_shadow_locked(
        &self,
        state: &mut PoolState,
        now: Instant,
        cost: NonZeroU32,
        tier: usize,
    ) -> (usize, u64) {
        let capacity_full = state.in_use >= self.max_concurrent.load(Ordering::Relaxed);
        // R8/S5: the enforced decision includes the class rule.
        let class_refused = !self.class_rule_holds(state, tier);
        let budget_full = match &state.rpm {
            Some(window) => !window.fits(now, cost.get()),
            None => false,
        };
        if let Some(window) = &state.rpm {
            // Still record the weighted token: while the window has room
            // for the cost the shadow request pays for it like any grant;
            // when it does not, the record fails and that refusal is exactly
            // what `budget_full` counts.
            let _ = window.try_record_weighted(now, cost.get());
        }
        if capacity_full || class_refused || budget_full {
            self.shadow_blocked_total.fetch_add(1, Ordering::Relaxed);
        }
        let lease = Self::start_lease_locked(state, self.slot_ttl, now, tier);
        // A shadow admission is a successful grant like any other.
        self.admitted_total.fetch_add(1, Ordering::Relaxed);
        lease
    }

    /// R6 runtime kill switch (S8). Atomic: never blocks an in-flight
    /// acquire; waiters already parked keep their bounded park.
    fn set_enforced(&self, enforced: bool) {
        self.enforced.store(enforced, Ordering::Relaxed);
    }

    /// The runtime kill switch state (S8): `true` while switched on (the
    /// initial state). Reports the switch, not any acquire's effective
    /// decision.
    fn is_enforced(&self) -> bool {
        self.enforced.load(Ordering::Relaxed)
    }

    /// S4 runtime concurrency limit setter: change the effective
    /// `max_concurrent` at runtime. Rejects `0` with
    /// [`crate::ConfigError::ZeroMaxConcurrent`] (the builder's rule) and
    /// changes nothing on rejection.
    ///
    /// Lowering never orphans in-flight leases: they keep full lease
    /// semantics (generation-guarded drop, [`Slot::extend`], TTL reclaim)
    /// and `in_use` stays consistent — the pool simply stops admitting new
    /// leases until `in_use` falls below the new limit, and `available`
    /// saturates to 0. Raising signals exactly the parked waiters the new
    /// capacity admits (no lost wake). Class reserves (R8/S3) are
    /// recomputed from the effective limit, and a hand-built degenerate
    /// config can be healed here.
    fn set_max_concurrent(&self, value: usize) -> Result<(), crate::ConfigError> {
        if value == 0 {
            return Err(crate::ConfigError::ZeroMaxConcurrent);
        }
        let mut state = Self::lock_state(&self.state);
        self.max_concurrent.store(value, Ordering::Relaxed);
        // R8/S3: the class reserves follow the effective limit.
        state.tier_reserved = compute_tier_reserved(value, &self.class_permille);
        // The setter rejects zero values, so this can only clear a
        // hand-built degenerate config (a zero RPM limit).
        self.never_admits.store(
            state.rpm.as_ref().is_some_and(|window| window.limit() == 0),
            Ordering::Relaxed,
        );
        // Raising the limit frees capacity for parked waiters: signal
        // exactly those that could now proceed. Lowering signals nobody —
        // in-flight leases are untouched and no new admission fits.
        let now = Instant::now();
        Self::wake_admissible(self, &state, now);
        Ok(())
    }

    /// S4 runtime RPM limit setter: change the effective RPM limit at
    /// runtime, or disable RPM limiting entirely with `None`. Rejects
    /// `Some(0)` ([`crate::ConfigError::ZeroMaxRequestsPerMinute`]) and an
    /// absurd limit ([`crate::ConfigError::MaxRequestsPerMinuteTooLarge`],
    /// the builder's rule), changing nothing on rejection.
    ///
    /// The grants already inside the window are kept: a lowered limit
    /// makes the window full for further grants until they slide out
    /// (`remaining` saturates to 0), a raised one admits immediately and
    /// signals the parked waiters the new budget admits. `None` → `Some`
    /// enables RPM limiting with a fresh window; `Some` → `None` disables
    /// it (any cost is then accepted by capacity alone).
    fn set_max_requests_per_minute(&self, value: Option<usize>) -> Result<(), crate::ConfigError> {
        if let Some(limit) = value {
            if limit == 0 {
                return Err(crate::ConfigError::ZeroMaxRequestsPerMinute);
            }
            let max = crate::max_window_capacity();
            if limit > max {
                return Err(crate::ConfigError::MaxRequestsPerMinuteTooLarge { value: limit, max });
            }
        }
        let mut state = Self::lock_state(&self.state);
        match (&mut state.rpm, value) {
            (Some(window), Some(limit)) => window.set_limit(limit),
            (None, Some(limit)) => {
                state.rpm = Some(crate::window::SlidingWindow::new(limit, self.rate_window));
            }
            (Some(_), None) => state.rpm = None,
            (None, None) => {}
        }
        // The setter rejects zero values, so this can only clear a
        // hand-built degenerate config.
        self.never_admits.store(
            self.max_concurrent.load(Ordering::Relaxed) == 0
                || state.rpm.as_ref().is_some_and(|window| window.limit() == 0),
            Ordering::Relaxed,
        );
        // A raised budget may admit parked waiters now; a lowered one
        // simply stops further grants until the window slides.
        let now = Instant::now();
        Self::wake_admissible(self, &state, now);
        Ok(())
    }

    /// Try to acquire without blocking. Refuses while any waiter is parked:
    /// this path may never barge ahead of the ticket queue (S4 fairness),
    /// so it returns `None` ("would block") instead of taking capacity from
    /// under a parked waiter.
    ///
    /// The anti-barge rule protects enforced fairness: an unenforced
    /// acquire (R6 shadow path) admits immediately even with waiters
    /// parked — with enforcement off there is no fairness left to protect.
    ///
    /// R2/S3: a cost above the configured limit can never be admitted — it
    /// is refused at once (`None` on this path, before the enforcement
    /// decision, so shadow mode refuses it too): no token, no capacity, no
    /// ticket spent. RPM limiting off accepts any cost.
    fn try_acquire(&self, cost: NonZeroU32, tier: usize) -> Option<(usize, u64)> {
        let mut state = Self::lock_state(&self.state);
        let now = Instant::now();
        let reclaimed = Self::reclaim_expired_locked(&mut state, now);
        self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
        if self.cost_too_large_error(&state, cost).is_some() {
            return None;
        }
        if !self.enforced_decision() {
            // R6: an unenforced decision is admitted immediately (S7) —
            // never parks, never sheds, never times out.
            return Some(self.admit_shadow_locked(&mut state, now, cost, tier));
        }
        if !state.queue.is_empty() {
            // A parked waiter holds claim to the next capacity; taking it
            // here would starve the queue.
            return None;
        }
        if state.in_use >= self.max_concurrent.load(Ordering::Relaxed) {
            return None;
        }
        // R8/S4: the class rule — a grant must leave every other tier's
        // unclaimed reserve intact.
        if !self.class_rule_holds(&state, tier) {
            return None;
        }
        if let Some(window) = &state.rpm {
            if !window.try_record_weighted(now, cost.get()) {
                return None;
            }
        }
        let lease = Self::start_lease_locked(&mut state, self.slot_ttl, now, tier);
        // R7: a grant on this path counts as admitted.
        self.admitted_total.fetch_add(1, Ordering::Relaxed);
        Some(lease)
    }

    /// Acquire, blocking until a lease of `cost` units is available, in
    /// strict ticket order (FIFO). The condvar wait is deadline-aware: even
    /// without any notification, a lease expiring on its own — or the rate
    /// window sliding — wakes us within a known bound, so there is no busy
    /// polling and no starvation. With a bounded queue (`max_waiters`), a
    /// caller that would have to park and finds the queue full is refused
    /// at once with `Overloaded` — no ticket, no capacity, no rate budget.
    /// `Err` is otherwise only `Exhausted` for permanently exhausted
    /// configurations (zero concurrency or zero RPM limit), never a hang.
    ///
    /// R2/S3: a cost above the configured limit can never be admitted — it
    /// is refused at once with `CostTooLarge` (before the enforcement
    /// decision and before the shed check): never parked, never timed out,
    /// nothing spent. A head waiter whose cost does not fit the remaining
    /// budget holds the head position (head-of-line) and always wakes and
    /// admits at a finite slide edge — the composition cannot deadlock.
    fn acquire_blocking(
        &self,
        cost: NonZeroU32,
        tier: usize,
    ) -> Result<(usize, u64), crate::AcquireError> {
        let mut state = Self::lock_state(&self.state);
        // Reclaim before the queue-bound check so a zombie's freed capacity
        // is visible to it: a shed caller is never refused capacity that
        // reclaim would have granted it.
        let now = Instant::now();
        let reclaimed = Self::reclaim_expired_locked(&mut state, now);
        self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
        if reclaimed > 0 {
            Self::wake_admissible(self, &state, now);
        }
        // R2/S3: a cost above the configured limit can never be admitted —
        // refused at once, before the enforcement decision (shadow mode
        // refuses it too) and before the shed check: no ticket, no capacity,
        // no rate token spent.
        if let Some(err) = self.cost_too_large_error(&state, cost) {
            return Err(crate::AcquireError::CostTooLarge(err));
        }
        if !self.enforced_decision() {
            // R6: an unenforced decision is admitted immediately (S7) —
            // before the shed check, so a shadow caller is never shed, and
            // before the ticket registration, so it never parks.
            return Ok(self.admit_shadow_locked(&mut state, now, cost, tier));
        }
        if let Some(err) = self.shed_if_queue_full_locked(&state, now, cost, tier) {
            // R7: a caller refused at once by the bounded queue counts as
            // shed; it takes no ticket, capacity or rate budget.
            self.shed_total.fetch_add(1, Ordering::Relaxed);
            return Err(crate::AcquireError::Overloaded(err));
        }
        // Register the ticket and the waiter's own signal, and bump the
        // waiting counter, in one critical section: an observer that sees
        // `waiting == k` through `stats()` (same lock) is guaranteed to see
        // `k` tickets queued in order.
        let (ticket, cvar, started_waiting_at) =
            Self::register_waiter_locked(&mut state, cost, tier);
        self.waiting.fetch_add(1, Ordering::Relaxed);
        loop {
            let now = Instant::now();
            let reclaimed = Self::reclaim_expired_locked(&mut state, now);
            self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
            if reclaimed > 0 {
                // This reclaim may have freed capacity for the head waiter
                // even when this caller is not the head.
                Self::wake_admissible(self, &state, now);
            }
            // Strict FIFO: only the head ticket may admit. A caller that is
            // not the head waits its turn even when capacity is free. With
            // classes configured (R8/S5) a waiter blocked only by its own
            // class's share is skipped by later admissible waiters, while a
            // waiter blocked by total capacity or by the rate budget still
            // holds the head position.
            let is_head = state.queue.front().is_some_and(|w| w.ticket == ticket);
            let position_ok = if state.tier_reserved.len() <= 1 {
                is_head
            } else {
                self.class_rule_holds(&state, tier) && self.ahead_all_class_blocked(&state, ticket)
            };
            if position_ok && state.in_use < self.max_concurrent.load(Ordering::Relaxed) {
                let admissible = match &state.rpm {
                    Some(window) => window.try_record_weighted(now, cost.get()),
                    None => true,
                };
                if admissible {
                    // R7: check whether this waiter actually parked before
                    // retiring its entry (the entry leaves the queue with
                    // the admission). An immediate admit (capacity was
                    // free) never parked and contributes zero parked time.
                    let was_parked = state
                        .queue
                        .iter()
                        .find(|w| w.ticket == ticket)
                        .is_some_and(|w| w.parked);
                    // Admitted as the head: retire this waiter's own entry
                    // (its signal leaves the queue with it).
                    Self::retire_ticket_locked(&mut state, ticket);
                    self.waiting.fetch_sub(1, Ordering::Relaxed);
                    let lease = Self::start_lease_locked(&mut state, self.slot_ttl, now, tier);
                    // R7: record the parked time only if the waiter
                    // actually parked (saturating sum).
                    if was_parked {
                        self.wait_nanos_total.fetch_add(
                            now.saturating_duration_since(started_waiting_at).as_nanos() as u64,
                            Ordering::Relaxed,
                        );
                    }
                    self.admitted_total.fetch_add(1, Ordering::Relaxed);
                    // Capacity may still be free after this admission (a
                    // burst of releases can free several slots at once):
                    // signal exactly as many further waiters as could
                    // proceed, each through its own signal.
                    Self::wake_admissible(self, &state, now);
                    return Ok(lease);
                }
                // Head blocked only by the rate budget (its own cost does
                // not fit): it holds the head position (head-of-line) and
                // everything behind it waits its turn. The window always
                // slides and every cost is at most the limit (S5: no
                // deadlock) — see the fairness rule in the module docs.
            }
            // Wait until a slot is returned, a lease expires, or the RPM
            // window slides — whichever comes first. Every state change that
            // could admit someone is paired with a targeted signal
            // (release/reclaim/admit/retirement) or with this bounded park
            // timeout.
            let wait_until = Self::next_wake(&state, now, cost);
            let timeout = match wait_until {
                Some(deadline) => deadline.saturating_duration_since(now),
                // No wake source exists. When this caller is the head, the
                // configuration can never admit a request (zero limits):
                // retire the ticket and surface exhaustion instead of
                // parking forever. When it is not the head the state is
                // transient — capacity is free (no lease deadlines exist)
                // and the head, already woken by the release that freed
                // this capacity, is about to admit; park a short beat and
                // recheck.
                None if is_head => {
                    Self::retire_ticket_locked(&mut state, ticket);
                    self.waiting.fetch_sub(1, Ordering::Relaxed);
                    Self::wake_admissible(self, &state, now);
                    return Err(crate::AcquireError::Exhausted(crate::ExhaustedError));
                }
                None => Duration::from_millis(1),
            };
            // Park on this waiter's own signal. Delivery is targeted: a wake
            // is never aimed at the wrong waiter and never needs forwarding.
            // No wake can be lost: signalling always happens under the state
            // lock, and this waiter rechecked the state under that same lock
            // just before parking, so a signal sent before the recheck is
            // impossible; a signal sent after it finds this waiter parked on
            // its own condvar. The park additionally carries the bounded
            // timeout computed above, so even a wake with no event behind it
            // expires on its own.
            Self::mark_parked_locked(&mut state, ticket);
            state = self.wait(&cvar, state, timeout);
        }
    }

    /// Acquire, blocking at most `timeout`, in strict ticket order. The
    /// deadline covers waiting for BOTH capacity and the RPM budget. Giving
    /// up never consumes a rate token: a token is recorded only on the admit
    /// path. The giving-up waiter retires its ticket without leaking or
    /// stalling the queue. With a bounded queue (`max_waiters`), a caller
    /// that would have to park and finds the queue full is refused at once
    /// with `Overloaded` instead of parking.
    ///
    /// A `timeout` so large that `now + timeout` cannot be represented waits
    /// on the pool's own wake sources only (effectively unbounded).
    ///
    /// R2/S3: a cost above the configured limit can never be admitted — it
    /// is refused at once with `CostTooLarge`, never parked and never timed
    /// out, nothing spent. A timed-out cost acquire spends nothing.
    fn acquire_for(
        &self,
        timeout: Duration,
        cost: NonZeroU32,
        tier: usize,
    ) -> Result<(usize, u64), crate::AcquireError> {
        let mut state = Self::lock_state(&self.state);
        // Reclaim before the queue-bound check so a zombie's freed capacity
        // is visible to it (see `acquire_blocking`).
        let now = Instant::now();
        let reclaimed = Self::reclaim_expired_locked(&mut state, now);
        self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
        if reclaimed > 0 {
            Self::wake_admissible(self, &state, now);
        }
        // R2/S3: a cost above the configured limit can never be admitted —
        // refused at once, before the enforcement decision (shadow mode
        // refuses it too), before the shed check and before the deadline
        // logic: never parked, never timed out, nothing spent.
        if let Some(err) = self.cost_too_large_error(&state, cost) {
            return Err(crate::AcquireError::CostTooLarge(err));
        }
        if !self.enforced_decision() {
            // R6: an unenforced decision is admitted immediately (S7) —
            // before the shed check and before the deadline logic, so a
            // shadow caller is never shed and never times out.
            return Ok(self.admit_shadow_locked(&mut state, now, cost, tier));
        }
        if let Some(err) = self.shed_if_queue_full_locked(&state, now, cost, tier) {
            // R7: a caller refused at once by the bounded queue counts as
            // shed; it takes no ticket, capacity or rate budget.
            self.shed_total.fetch_add(1, Ordering::Relaxed);
            return Err(crate::AcquireError::Overloaded(err));
        }
        let (ticket, cvar, started_waiting_at) =
            Self::register_waiter_locked(&mut state, cost, tier);
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let caller_deadline = Instant::now().checked_add(timeout);
        loop {
            let now = Instant::now();
            let reclaimed = Self::reclaim_expired_locked(&mut state, now);
            self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
            if reclaimed > 0 {
                Self::wake_admissible(self, &state, now);
            }
            // R8/S5: with classes configured a waiter blocked only by its
            // own class's share is skipped by later admissible waiters;
            // a waiter blocked by total capacity or by the rate budget
            // still holds the head position.
            let is_head = state.queue.front().is_some_and(|w| w.ticket == ticket);
            let position_ok = if state.tier_reserved.len() <= 1 {
                is_head
            } else {
                self.class_rule_holds(&state, tier) && self.ahead_all_class_blocked(&state, ticket)
            };
            if position_ok && state.in_use < self.max_concurrent.load(Ordering::Relaxed) {
                let admissible = match &state.rpm {
                    Some(window) => window.try_record_weighted(now, cost.get()),
                    None => true,
                };
                if admissible {
                    // R7: check whether this waiter actually parked before
                    // retiring its entry (the entry leaves the queue with
                    // the admission). An immediate admit (capacity was
                    // free) never parked and contributes zero parked time.
                    let was_parked = state
                        .queue
                        .iter()
                        .find(|w| w.ticket == ticket)
                        .is_some_and(|w| w.parked);
                    // Admitted as the head: retire this waiter's own entry
                    // (its signal leaves the queue with it).
                    Self::retire_ticket_locked(&mut state, ticket);
                    self.waiting.fetch_sub(1, Ordering::Relaxed);
                    let lease = Self::start_lease_locked(&mut state, self.slot_ttl, now, tier);
                    // R7: record the parked time only if the waiter
                    // actually parked (saturating sum).
                    if was_parked {
                        self.wait_nanos_total.fetch_add(
                            now.saturating_duration_since(started_waiting_at).as_nanos() as u64,
                            Ordering::Relaxed,
                        );
                    }
                    self.admitted_total.fetch_add(1, Ordering::Relaxed);
                    // Capacity may still be free after this admission: signal
                    // exactly as many further waiters as could proceed, each
                    // through its own signal.
                    Self::wake_admissible(self, &state, now);
                    return Ok(lease);
                }
            }
            if let Some(caller_deadline) = caller_deadline {
                if now >= caller_deadline {
                    // Give up: retire the ticket and its signal so it neither
                    // leaks nor stalls the queue behind it.
                    Self::retire_ticket_locked(&mut state, ticket);
                    self.waiting.fetch_sub(1, Ordering::Relaxed);
                    Self::wake_admissible(self, &state, now);
                    // R7: a bounded acquire that gave up counts as timed out;
                    // it consumed no rate token.
                    self.timed_out_total.fetch_add(1, Ordering::Relaxed);
                    return Err(crate::AcquireError::TimedOut(crate::AcquireTimeout));
                }
            }
            let wait_until = Self::next_wake(&state, now, cost);
            let wake = match (wait_until, caller_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (pool_wake, caller) => pool_wake.or(caller),
            };
            // A zero-length wake would busy-spin; park a short beat instead.
            let dur = match wake {
                Some(deadline) => deadline.saturating_duration_since(now),
                None => Duration::from_millis(1),
            };
            // Park on this waiter's own signal — targeted delivery, no
            // forwarding, and the bounded wake above guarantees the park
            // expires on its own (see the no-lost-wake rule in
            // `acquire_blocking`).
            Self::mark_parked_locked(&mut state, ticket);
            state = self.wait(
                &cvar,
                state,
                if dur.is_zero() {
                    Duration::from_millis(1)
                } else {
                    dur
                },
            );
        }
    }

    /// Earliest instant at which this pool could admit a grant of `cost`
    /// units: the next lease deadline, the earliest instant the RPM window
    /// fits the cost (`next_admissible_at`), or `None` when no wake source
    /// exists (permanently exhausted configuration, or the budget already
    /// fits the cost — a capacity-bound waiter then rechecks on its short
    /// bounded park).
    fn next_wake(state: &PoolState, now: Instant, cost: NonZeroU32) -> Option<Instant> {
        let lease_wait = state
            .active
            .iter()
            .flatten()
            .map(|lease| lease.deadline)
            .min();
        let rpm_wait = state
            .rpm
            .as_ref()
            .and_then(|window| window.next_admissible_at(now, cost.get()));
        [lease_wait, rpm_wait].into_iter().flatten().min()
    }

    /// Park on one waiter's own signal for up to `timeout`, tolerating
    /// poisoning. Each parked waiter has its own condvar, so a signal can
    /// never land on the wrong waiter, and every park carries a bounded
    /// timeout, so no wake can be lost (see the module docs).
    fn wait<'a>(
        &self,
        cvar: &Condvar,
        state: MutexGuard<'a, PoolState>,
        timeout: Duration,
    ) -> MutexGuard<'a, PoolState> {
        let (guard, _) = match cvar.wait_timeout(state, timeout) {
            Ok(pair) => pair,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
    }

    /// Reclaim zombie leases. Returns the count reclaimed.
    fn reclaim_expired(&self) -> usize {
        let mut state = Self::lock_state(&self.state);
        let now = Instant::now();
        let reclaimed = Self::reclaim_expired_locked(&mut state, now);
        self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
        if reclaimed > 0 {
            // Freed capacity belongs to the head of the ticket queue.
            Self::wake_admissible(self, &state, now);
        }
        reclaimed
    }

    /// Count zombie leases without reclaiming them.
    fn count_expired(&self) -> usize {
        let state = Self::lock_state(&self.state);
        let now = Instant::now();
        state
            .active
            .iter()
            .flatten()
            .filter(|lease| lease.deadline <= now)
            .count()
    }

    /// R10/S6 admission probe: what a cost-1 `try_acquire` would decide
    /// right now, under the acquire paths' precedence — parked waiters or
    /// full capacity mean [`crate::Admission::Busy`]; otherwise an exhausted
    /// rate budget means [`crate::Admission::RateLimited`] carrying the
    /// exact earliest slide edge for a cost-1 grant; otherwise
    /// [`crate::Admission::Ready`].
    ///
    /// Read-only: it consumes no ticket, no capacity and no rate budget, and
    /// it takes the pool lock briefly without reclaiming anything (a zombie
    /// lease still holds its capacity until an acquire path reclaims it).
    /// The probe reports the **enforced** decision: shadow mode and the kill
    /// switch are the documented exception to enforcement and the probe does
    /// not reproduce them — it answers what enforcement would decide. The
    /// per-acquire `enforce_permille` sample is not reproduced either: it
    /// consumes the sequence counter, which a read-only probe must not do.
    fn admission(&self) -> crate::Admission {
        let now = Instant::now();
        let state = Self::lock_state(&self.state);
        // Precedence, exactly as the acquire paths ask it: a parked waiter
        // or full capacity blocks admission first; the rate budget is the
        // last gate before Ready.
        if !state.queue.is_empty() || state.in_use >= self.max_concurrent.load(Ordering::Relaxed) {
            return crate::Admission::Busy;
        }
        if let Some(window) = &state.rpm {
            if let Some(edge) = window.next_admissible_at(now, 1) {
                return crate::Admission::RateLimited {
                    retry_after: edge.saturating_duration_since(now),
                };
            }
        }
        crate::Admission::Ready
    }

    /// R5/S7 rate-limit snapshot for headers: the cheap view of the RPM
    /// window — limit, window length, remaining budget (saturating) and the
    /// time until the earliest grant leaves it (`None` when the window holds
    /// no grant). `None` when RPM limiting is off. Like [`Self::stats`], a
    /// snapshot and not a consistent view: the fields are read under the
    /// pool lock and the window lock.
    fn rate_limit_snapshot(&self) -> Option<crate::RateLimitSnapshot> {
        // S4: the window can be replaced at runtime (enable/disable), so
        // the pool lock guards the read; lock order stays state→window.
        let state = Self::lock_state(&self.state);
        let window = state.rpm.as_ref()?;
        let now = Instant::now();
        let limit = window.limit();
        let used = window.used(now);
        Some(crate::RateLimitSnapshot {
            limit,
            window: window.window(),
            remaining: limit.saturating_sub(used),
            reset_after: window.reset_after(now),
        })
    }

    /// Point-in-time snapshot of the pool counters. Fields are read one at a
    /// time (pool lock for capacity, window lock under it for RPM), so this
    /// is a snapshot, not a consistent view. Lock order stays state→window.
    fn stats(&self) -> crate::Stats {
        let now = Instant::now();
        let state = Self::lock_state(&self.state);
        let active = state.in_use;
        // R7 `oldest_wait`: the head parked waiter's age right now, read
        // under the same pool lock — `None` when nobody is parked.
        let oldest_wait = state
            .queue
            .front()
            .map(|waiter| now.saturating_duration_since(waiter.started_waiting_at));
        let (rpm_used, rpm_remaining, rpm_limit) = match &state.rpm {
            Some(window) => {
                // R2/S4: `rpm_used` is the summed weight of the grants still
                // inside the window (identical to the grant count when every
                // cost is 1); `rpm_remaining` is the budget left, saturating.
                let used = window.used(now);
                (
                    Some(used),
                    Some(window.limit().saturating_sub(used)),
                    Some(window.limit()),
                )
            }
            None => (None, None, None),
        };
        let max_concurrent = self.max_concurrent.load(Ordering::Relaxed);
        drop(state);
        crate::Stats {
            active,
            max_concurrent,
            available: max_concurrent.saturating_sub(active),
            waiting: self.waiting.load(Ordering::Relaxed),
            expired_total: self.expired_total.load(Ordering::Relaxed),
            rpm_used,
            rpm_remaining,
            rpm_limit,
            admitted_total: self.admitted_total.load(Ordering::Relaxed),
            shed_total: self.shed_total.load(Ordering::Relaxed),
            timed_out_total: self.timed_out_total.load(Ordering::Relaxed),
            shadow_blocked_total: self.shadow_blocked_total.load(Ordering::Relaxed),
            wait_nanos_total: self.wait_nanos_total.load(Ordering::Relaxed),
            oldest_wait,
        }
    }
}

impl std::fmt::Debug for Pool {
    /// Renders the pool configuration and a live snapshot of its counters
    /// (in use, queued waiters, expired total). Takes the pool lock briefly;
    /// poison-tolerant, so formatting never panics on a poisoned mutex.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = Self::lock_state(&self.state);
        f.debug_struct("Pool")
            .field(
                "max_concurrent",
                &self.max_concurrent.load(Ordering::Relaxed),
            )
            .field("slot_ttl", &self.slot_ttl)
            .field("mode", &self.mode)
            .field("enforce_permille", &self.enforce_permille)
            .field("classes", &self.class_names)
            .field("enforced", &self.enforced.load(Ordering::Relaxed))
            .field("in_use", &state.in_use)
            .field("queued_waiters", &state.queue.len())
            .field("waiting", &self.waiting.load(Ordering::Relaxed))
            .field("expired_total", &self.expired_total.load(Ordering::Relaxed))
            .finish()
    }
}

/// Thread-safe semaphore that manages the bounded slot pool.
///
/// The owning `Arc<Pool>` lives here (and in every [`Slot`]); the pool
/// stores no self-reference, so the constructor cannot produce an
/// uninitialised pool and no bootstrap panic path exists.
#[derive(Clone)]
pub struct Semaphore {
    pool: Arc<Pool>,
}

impl Semaphore {
    // S4 added `rate_window` (see `Pool::new`); flat parameter list kept.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        max_concurrent: usize,
        slot_ttl: Duration,
        rpm: Option<crate::window::SlidingWindow>,
        rate_window: Duration,
        max_waiters: Option<usize>,
        mode: crate::Mode,
        enforce_permille: u16,
        classes: Vec<crate::ClassSpec>,
    ) -> Self {
        let pool = Arc::new(Pool::new(
            max_concurrent,
            slot_ttl,
            rpm,
            rate_window,
            max_waiters,
            mode,
            enforce_permille,
            classes,
        ));
        Self { pool }
    }

    /// R8/S5: resolve a class name to its tier index (`1 + declaration
    /// index`), or `None` when the limiter has no such class.
    pub fn class_tier(&self, name: &str) -> Option<usize> {
        self.pool.class_tier(name)
    }

    /// Acquire a lease of `cost` units (R2). Blocks until one is available,
    /// in strict ticket order. With a bounded queue, a caller that would
    /// have to park and finds the queue full is refused at once with
    /// `Overloaded`. `Err` is otherwise only `Exhausted` for permanently
    /// exhausted configurations (zero concurrency or zero RPM limit), never
    /// a hang — and `CostTooLarge` at once for a cost above the configured
    /// limit (never parked, nothing spent).
    pub fn acquire(&self, cost: NonZeroU32) -> Result<Slot, crate::AcquireError> {
        let (id, generation) = self.pool.acquire_blocking(cost, TIER_SHARED)?;
        Ok(Slot {
            id,
            generation,
            pool: Arc::clone(&self.pool),
        })
    }

    /// R8/S5: acquire a lease of `cost` units for a named class tier,
    /// blocking until it is admissible (capacity, class rule, rate budget).
    pub fn acquire_class(
        &self,
        tier: usize,
        cost: NonZeroU32,
    ) -> Result<Slot, crate::AcquireError> {
        let (id, generation) = self.pool.acquire_blocking(cost, tier)?;
        Ok(Slot {
            id,
            generation,
            pool: Arc::clone(&self.pool),
        })
    }

    /// Acquire a lease of `cost` units (R2), blocking at most `timeout`.
    /// Returns `Err(TimedOut)` when the budget (capacity and RPM) does not
    /// become available in time, `Err(CostTooLarge)` at once when the cost
    /// can never fit the configured limit, or `Err(Overloaded)` at once when
    /// a bounded queue is full and this caller would have to park.
    pub fn acquire_for(
        &self,
        timeout: Duration,
        cost: NonZeroU32,
    ) -> Result<Slot, crate::AcquireError> {
        let (id, generation) = self.pool.acquire_for(timeout, cost, TIER_SHARED)?;
        Ok(Slot {
            id,
            generation,
            pool: Arc::clone(&self.pool),
        })
    }

    /// R8/S5: acquire a lease of `cost` units for a named class tier,
    /// blocking at most `timeout`.
    pub fn acquire_for_class(
        &self,
        tier: usize,
        timeout: Duration,
        cost: NonZeroU32,
    ) -> Result<Slot, crate::AcquireError> {
        let (id, generation) = self.pool.acquire_for(timeout, cost, tier)?;
        Ok(Slot {
            id,
            generation,
            pool: Arc::clone(&self.pool),
        })
    }

    /// Try to acquire a lease of `cost` units (R2) without blocking. Refuses
    /// while any waiter is parked (never barges ahead of the ticket queue).
    /// A cost above the configured limit is refused at once as `None`
    /// (nothing spent), exactly like any other non-admissible cost.
    pub fn try_acquire(&self, cost: NonZeroU32) -> Option<Slot> {
        let (id, generation) = self.pool.try_acquire(cost, TIER_SHARED)?;
        Some(Slot {
            id,
            generation,
            pool: Arc::clone(&self.pool),
        })
    }

    /// R8/S5: try to acquire a lease of `cost` units for a named class
    /// tier without blocking.
    pub fn try_acquire_class(&self, tier: usize, cost: NonZeroU32) -> Option<Slot> {
        let (id, generation) = self.pool.try_acquire(cost, tier)?;
        Some(Slot {
            id,
            generation,
            pool: Arc::clone(&self.pool),
        })
    }

    /// Reclaim expired leases. Returns the count reclaimed.
    pub fn reclaim_expired(&self) -> usize {
        self.pool.reclaim_expired()
    }

    /// Count expired leases without reclaiming.
    pub fn count_expired(&self) -> usize {
        self.pool.count_expired()
    }

    /// Snapshot of the pool counters (see [`crate::Stats`]).
    pub fn stats(&self) -> crate::Stats {
        self.pool.stats()
    }

    /// R10/S6 admission probe (see [`Pool::admission`]): the enforced-path
    /// decision a cost-1 `try_acquire` would make right now. Read-only.
    pub fn admission(&self) -> crate::Admission {
        self.pool.admission()
    }

    /// R5/S7 rate-limit snapshot for headers (see [`Pool::rate_limit_snapshot`]).
    pub fn rate_limit_snapshot(&self) -> Option<crate::RateLimitSnapshot> {
        self.pool.rate_limit_snapshot()
    }

    /// R6 runtime kill switch (S8): off sends every later acquire down the
    /// shadow path; on restores enforcement subject to mode and sample.
    pub fn set_enforced(&self, enforced: bool) {
        self.pool.set_enforced(enforced);
    }

    /// The runtime kill switch state (S8): `true` while switched on.
    pub fn is_enforced(&self) -> bool {
        self.pool.is_enforced()
    }

    /// S4 runtime concurrency limit setter (see [`Pool::set_max_concurrent`]).
    pub fn set_max_concurrent(&self, value: usize) -> Result<(), crate::ConfigError> {
        self.pool.set_max_concurrent(value)
    }

    /// S4 runtime RPM limit setter (see [`Pool::set_max_requests_per_minute`]).
    pub fn set_max_requests_per_minute(
        &self,
        value: Option<usize>,
    ) -> Result<(), crate::ConfigError> {
        self.pool.set_max_requests_per_minute(value)
    }
}

#[cfg(test)]
mod regression_specs {
    use super::*;

    /// The cost-1 grant every pre-cost API call uses (R2/S3: `acquire`,
    /// `try_acquire` and `try_acquire_for` are exactly cost 1).
    fn cost_one() -> NonZeroU32 {
        NonZeroU32::new(1).expect("1 is a valid NonZeroU32")
    }

    /// Reclaimed lease ids must return to the free list so `active` stays
    /// bounded by max_concurrent across zombie cycles (verifier blocker).
    #[test]
    fn reclaim_returns_ids_to_free_list() {
        let sem = Semaphore::new(
            2,
            Duration::from_millis(20),
            None,
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![],
        );
        let _s1 = sem.try_acquire(cost_one()).unwrap();
        let _s2 = sem.try_acquire(cost_one()).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(sem.reclaim_expired(), 2);
        {
            let state = sem.pool.state.lock().unwrap();
            assert_eq!(state.free.len(), 2, "reclaimed ids must be reusable");
        }
        let _a = sem.try_acquire(cost_one()).expect("capacity after reclaim");
        let _b = sem.try_acquire(cost_one()).expect("capacity after reclaim");
        assert!(
            sem.try_acquire(cost_one()).is_none(),
            "capacity stays bounded at max"
        );
        let state = sem.pool.state.lock().unwrap();
        assert!(
            state.active.len() <= 2,
            "active leaked {} ids; free={:?}",
            state.active.len(),
            state.free
        );
        assert_eq!(
            state.in_use,
            state.active.iter().flatten().count(),
            "in_use must equal live lease count"
        );
    }

    /// Zero limits must surface exhaustion instead of parking forever.
    #[test]
    fn degenerate_zero_limits_surface_exhausted() {
        let sem = Semaphore::new(
            0,
            Duration::from_secs(30),
            None,
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![],
        );
        assert!(sem.try_acquire(cost_one()).is_none());
        assert!(
            sem.acquire(cost_one()).is_err(),
            "zero concurrency must not hang"
        );

        let window = crate::window::SlidingWindow::new(0, Duration::from_secs(60));
        let sem = Semaphore::new(
            5,
            Duration::from_secs(30),
            Some(window),
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![],
        );
        assert!(sem.try_acquire(cost_one()).is_none());
        assert!(sem.acquire(cost_one()).is_err(), "zero RPM must not hang");

        // A bounded queue never turns a degenerate config into `Overloaded`
        // or a hang: exhaustion comes first, whatever the bound says.
        for bound in [Some(0), Some(2)] {
            let sem = Semaphore::new(
                0,
                Duration::from_secs(30),
                None,
                Duration::from_secs(60),
                bound,
                crate::Mode::Enforce,
                1000,
                vec![],
            );
            assert!(matches!(
                sem.acquire(cost_one()),
                Err(crate::AcquireError::Exhausted(_))
            ));
            let window = crate::window::SlidingWindow::new(0, Duration::from_secs(60));
            let sem = Semaphore::new(
                5,
                Duration::from_secs(30),
                Some(window),
                Duration::from_secs(60),
                bound,
                crate::Mode::Enforce,
                1000,
                vec![],
            );
            assert!(matches!(
                sem.acquire(cost_one()),
                Err(crate::AcquireError::Exhausted(_))
            ));
        }
    }
}
