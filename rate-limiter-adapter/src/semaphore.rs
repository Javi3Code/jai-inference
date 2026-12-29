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
//! One refinement (S4/T6): a runtime RPM lowering (or enable) below a
//! parked waiter's weighted cost makes that grant permanently inadmissible —
//! the setter signals exactly those waiters and each retires promptly with
//! `CostTooLarge` (no debit, no stale ticket), instead of sleeping until a
//! timeout or the TTL. A raise or an unchanged limit never signals them;
//! the acquire and release hot paths never scan the queue.
//!
//! With priority classes configured (R8/S5) one refinement applies: a
//! waiter blocked *only* by its own class's share is skipped by later
//! waiters whose bounds allow (their arrival order preserved among them),
//! while a waiter blocked by total capacity or by the rate budget still
//! holds the head position exactly as above. Single-tier configs (no
//! classes) behave exactly as before: the class rule reduces to the plain
//! capacity check and only the head may admit.
//!
//! # Adaptive concurrency limit (R9)
//!
//! With `Config.adaptive` configured the pool admits against an
//! effective `limit` (S7-S8) instead of `max_concurrent`: it starts at
//! `max_concurrent` and moves deterministically with the latencies fed
//! through `observe_latency` — a spike shrinks it per `limit * min_rtt /
//! short` (floored at `min_concurrency`), stable samples recover one slot
//! per `increase_every` non-queuing samples, up to `max_concurrent` (a
//! recovery signals the parked waiters the new capacity admits — no lost
//! wake). Every enforced capacity check reads the effective limit, so
//! admissions park at `in_use == limit`; the limit never exceeds
//! `max_concurrent`, and the class rule still computes its reserves from
//! `max_concurrent`. Shadow admissions still exceed the limit (the
//! documented exception), and the enforced decision `shadow_blocked_total`
//! counts uses the effective limit. With adaptive off `observe_latency`
//! is a no-op and every check reads `max_concurrent` exactly as before.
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
//! budget)` entries — each through its own signal. The rare runtime RPM
//! setter additionally signals the waiters a lowered limit makes permanently
//! inadmissible (they retire with `CostTooLarge`; see the fairness section).
//! Delivery is O(1) per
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
//! # Constant per-waiter queue operations (S8)
//!
//! The ticket queue is an arena of waiter nodes with a ticket index and two
//! linked orders — the global ticket-order list and one FIFO list per tier:
//! registration, retirement, park marking, head and length reads are O(1)
//! whatever the queue depth. The wake sweep is a per-tier merge that visits
//! only admissible waiters (a class-blocked tier is never visited), the
//! class-fairness check reads the per-tier fronts, and the lazy reclaim and
//! the park-timeout computation read a lease-deadline min-heap instead of
//! rescanning the active leases. No operation's cost scales with queue
//! depth; the semantics above are unchanged.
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

use std::collections::{HashMap, VecDeque};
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
                    // S8: the deadline heap follows the renewal (a renewal
                    // only ever pushes a deadline later).
                    state.deadlines.update_deadline(self.id, deadline);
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

/// One parked-waiter entry in the ticket queue: the waiter plus its place in
/// two doubly linked lists — the global ticket-order list (arrival order;
/// its head is the only waiter that may admit) and its tier's FIFO list
/// (ticket order within the tier — the structure that lets the wake sweep
/// and the class-fairness check skip a class-blocked run without visiting
/// it). S8: entries live in an arena indexed by `usize`; retirement unlinks
/// an entry in O(1) whatever its position, so no operation's cost scales
/// with queue depth.
struct WaiterNode {
    waiter: Waiter,
    /// Global ticket-order doubly linked list.
    g_prev: Option<usize>,
    g_next: Option<usize>,
    /// The waiter's tier FIFO doubly linked list.
    t_prev: Option<usize>,
    t_next: Option<usize>,
}

/// The parked-waiter ticket queue (S8): an arena of [`WaiterNode`]s with a
/// ticket index, the global ticket-order doubly linked list and one FIFO
/// list per tier. Every operation the acquire paths run per waiter —
/// register, retire, mark parked, read the head, read the length, resolve a
/// ticket — is O(1) (the ticket index is a hash lookup); the wake sweep and
/// the class-fairness check read the per-tier fronts. No operation's cost
/// scales with queue depth.
struct TicketQueue {
    /// Arena of entries; `None` once the entry retired (its index goes to
    /// `free` and is reused by a later registration).
    nodes: Vec<Option<WaiterNode>>,
    /// Free arena indices.
    free: Vec<usize>,
    /// Head and tail of the global ticket-order list.
    head: Option<usize>,
    back: Option<usize>,
    /// Head and tail of each tier's FIFO list (index = tier).
    tier_head: Vec<Option<usize>>,
    tier_back: Vec<Option<usize>>,
    /// Number of live entries.
    len: usize,
    /// Ticket -> arena index.
    by_ticket: HashMap<u64, usize>,
}

impl TicketQueue {
    fn new(tier_count: usize) -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            back: None,
            tier_head: vec![None; tier_count],
            tier_back: vec![None; tier_count],
            len: 0,
            by_ticket: HashMap::new(),
        }
    }

    /// Append a waiter at the tail of the global ticket-order list and of
    /// its tier's FIFO list. O(1).
    fn push_back(&mut self, ticket: u64, waiter: Waiter) {
        let tier = waiter.tier;
        let idx = match self.free.pop() {
            Some(idx) => idx,
            None => self.nodes.len(),
        };
        let node = WaiterNode {
            waiter,
            g_prev: self.back,
            g_next: None,
            t_prev: self.tier_back[tier],
            t_next: None,
        };
        match self.back {
            Some(prev) => {
                if let Some(node) = self.nodes[prev].as_mut() {
                    node.g_next = Some(idx);
                }
            }
            None => self.head = Some(idx),
        }
        self.back = Some(idx);
        match self.tier_back[tier] {
            Some(prev) => {
                if let Some(node) = self.nodes[prev].as_mut() {
                    node.t_next = Some(idx);
                }
            }
            None => self.tier_head[tier] = Some(idx),
        }
        self.tier_back[tier] = Some(idx);
        if idx < self.nodes.len() {
            self.nodes[idx] = Some(node);
        } else {
            self.nodes.push(Some(node));
        }
        self.by_ticket.insert(ticket, idx);
        self.len += 1;
    }

    /// Remove a waiter's entry (admission, timeout or exhaustion exit).
    /// O(1): unlink from both lists, free the arena slot, drop the index.
    /// A retired ticket is a no-op (the index is already gone), so a double
    /// retirement can neither corrupt the lists nor leak an entry: the
    /// queue shrinks by exactly one and stays in ticket order.
    fn retire(&mut self, ticket: u64) {
        let Some(idx) = self.by_ticket.remove(&ticket) else {
            return;
        };
        let Some(node) = self.nodes[idx].take() else {
            return;
        };
        let WaiterNode {
            waiter,
            g_prev,
            g_next,
            t_prev,
            t_next,
        } = node;
        let tier = waiter.tier;
        match g_prev {
            Some(prev) => {
                if let Some(node) = self.nodes[prev].as_mut() {
                    node.g_next = g_next;
                }
            }
            None => self.head = g_next,
        }
        match g_next {
            Some(next) => {
                if let Some(node) = self.nodes[next].as_mut() {
                    node.g_prev = g_prev;
                }
            }
            None => self.back = g_prev,
        }
        match t_prev {
            Some(prev) => {
                if let Some(node) = self.nodes[prev].as_mut() {
                    node.t_next = t_next;
                }
            }
            None => self.tier_head[tier] = t_next,
        }
        match t_next {
            Some(next) => {
                if let Some(node) = self.nodes[next].as_mut() {
                    node.t_prev = t_prev;
                }
            }
            None => self.tier_back[tier] = t_prev,
        }
        self.free.push(idx);
        self.len -= 1;
    }

    /// Mark this waiter as having parked on its condvar at least once.
    /// O(1) through the ticket index; a retired ticket is a no-op.
    fn mark_parked(&mut self, ticket: u64) {
        if let Some(idx) = self.by_ticket.get(&ticket) {
            if let Some(node) = self.nodes[*idx].as_mut() {
                node.waiter.parked = true;
            }
        }
    }

    /// Whether this waiter actually parked at least once. O(1) through the
    /// ticket index; `false` for a retired or unknown ticket.
    fn was_parked(&self, ticket: u64) -> bool {
        self.by_ticket
            .get(&ticket)
            .and_then(|idx| self.nodes[*idx].as_ref())
            .is_some_and(|node| node.waiter.parked)
    }

    /// The head of the global ticket-order list, if any.
    fn head(&self) -> Option<&WaiterNode> {
        self.head.and_then(|idx| self.nodes[idx].as_ref())
    }

    /// The head's ticket: the only ticket that may admit (strict FIFO).
    fn head_ticket(&self) -> Option<u64> {
        self.head().map(|node| node.waiter.ticket)
    }

    /// The head's wait-start instant (the `oldest_wait` snapshot source).
    fn head_started_waiting_at(&self) -> Option<Instant> {
        self.head().map(|node| node.waiter.started_waiting_at)
    }

    /// The front of a tier's FIFO list — its earliest waiter, the only one
    /// of the tier that can stand ahead of any given ticket.
    fn tier_front(&self, tier: usize) -> Option<&WaiterNode> {
        self.tier_head[tier].and_then(|idx| self.nodes[idx].as_ref())
    }

    /// Visit every live entry in ticket (arrival) order. The rare runtime
    /// setter path only (S4/T6: signalling the waiters a lowered RPM limit
    /// makes permanently inadmissible) — every acquire-path operation stays
    /// O(1) and the wake sweep never scans the queue (S8/F4).
    fn for_each_in_ticket_order(&self, mut visit: impl FnMut(&WaiterNode)) {
        let mut idx = self.head;
        while let Some(i) = idx {
            let Some(node) = self.nodes[i].as_ref() else {
                break;
            };
            visit(node);
            idx = node.g_next;
        }
    }

    /// The arena index of a tier's FIFO front (the wake sweep's cursor seed).
    fn tier_front_idx(&self, tier: usize) -> Option<usize> {
        self.tier_head[tier]
    }

    /// The entry at an arena index (the wake sweep's per-tier cursors).
    fn node(&self, idx: usize) -> Option<&WaiterNode> {
        self.nodes[idx].as_ref()
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// One deadline-heap entry: a live lease's expiry, its id and generation.
type LeaseDeadlineEntry = (Instant, usize, u64);

/// Min-heap of live lease deadlines with an exact position index (S8): the
/// earliest deadline is an O(1) peek, a renewal moves the entry in
/// O(log n), and a release or reclaim removes it in O(log n) — so the lazy
/// reclaim inside every acquire costs O(reclaimed x log active) and the
/// blocking paths' wake deadline is an O(1) peek, never a rescan of the
/// active leases. The position map holds exactly the live leases, so no
/// stale entry survives a release or reclaim and the heap size equals the
/// live-lease count.
struct DeadlineHeap {
    /// Min-heap by `(deadline, id, generation)`; index 0 is the earliest.
    heap: Vec<LeaseDeadlineEntry>,
    /// Lease id -> heap index, for the live leases only.
    pos: HashMap<usize, usize>,
}

impl DeadlineHeap {
    fn new() -> Self {
        Self {
            heap: Vec::new(),
            pos: HashMap::new(),
        }
    }

    /// The earliest live deadline, O(1).
    fn peek(&self) -> Option<&LeaseDeadlineEntry> {
        self.heap.first()
    }

    /// Insert a live lease's entry. O(log n).
    fn push(&mut self, entry: LeaseDeadlineEntry) {
        let (deadline, id, generation) = entry;
        self.pos.insert(id, self.heap.len());
        self.heap.push((deadline, id, generation));
        self.sift_up(self.heap.len() - 1);
    }

    /// Move a live lease's deadline. A renewal only ever pushes a deadline
    /// later; both sift directions are handled so any change stays exact.
    /// O(log n). A missing entry is a no-op: the caller checks the
    /// generation on the lease itself.
    fn update_deadline(&mut self, id: usize, deadline: Instant) {
        if let Some(&idx) = self.pos.get(&id) {
            let entry = &mut self.heap[idx];
            if entry.1 == id {
                let old = entry.0;
                entry.0 = deadline;
                if deadline < old {
                    self.sift_up(idx);
                } else {
                    self.sift_down(idx);
                }
            }
        }
    }

    /// Remove a live lease's entry (release or reclaim). O(log n); the
    /// displaced element's position is repaired.
    fn remove_lease(&mut self, id: usize) -> Option<LeaseDeadlineEntry> {
        let idx = self.pos.remove(&id)?;
        Some(self.remove_at(idx))
    }

    /// Pop the earliest entry (the reclaim loop). O(log n).
    fn pop_min(&mut self) -> Option<LeaseDeadlineEntry> {
        let entry = *self.heap.first()?;
        self.pos.remove(&entry.1);
        Some(self.remove_at(0))
    }

    /// Remove the element at `idx`, returning it and repairing the heap and
    /// the position map. O(log n).
    fn remove_at(&mut self, idx: usize) -> LeaseDeadlineEntry {
        let removed = self.heap.swap_remove(idx);
        if idx < self.heap.len() {
            // The displaced last element took `idx`; repair its position
            // and restore the heap order around it.
            let moved = self.heap[idx];
            self.pos.insert(moved.1, idx);
            self.sift_down(idx);
            self.sift_up(idx);
        }
        removed
    }

    fn sift_up(&mut self, mut idx: usize) {
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if self.heap[idx] < self.heap[parent] {
                self.heap.swap(idx, parent);
                self.pos.insert(self.heap[idx].1, idx);
                self.pos.insert(self.heap[parent].1, parent);
                idx = parent;
            } else {
                break;
            }
        }
    }

    fn sift_down(&mut self, mut idx: usize) {
        let len = self.heap.len();
        loop {
            let mut target = idx;
            let left = 2 * idx + 1;
            if left < len && self.heap[left] < self.heap[target] {
                target = left;
            }
            let right = 2 * idx + 2;
            if right < len && self.heap[right] < self.heap[target] {
                target = right;
            }
            if target == idx {
                break;
            }
            self.heap.swap(idx, target);
            self.pos.insert(self.heap[idx].1, idx);
            self.pos.insert(self.heap[target].1, target);
            idx = target;
        }
    }
}

/// R9/S7 adaptive controller state, guarded by the pool lock: the
/// effective admission limit plus the sample-driven estimators. Every
/// step is deterministic — no wall clock — and saturating, so no sample
/// value can overflow the state.
#[derive(Debug)]
struct AdaptiveState {
    /// The current effective admission limit: starts at `max_concurrent`
    /// and moves with the observed latencies (S7). Never exceeds
    /// `max_concurrent` — the S4 runtime setter clamps it — and stays at
    /// or above `min_concurrency` whenever the floor is reachable: the
    /// setter keeps it inside
    /// `[min(min_concurrency, new max), new max]` (S13), so the floor
    /// never exceeds the new max and raising the max back restores it.
    limit: usize,
    /// The lowest latency sample seen so far, in nanos (`None` before the
    /// first sample).
    min_rtt: Option<u64>,
    /// Short EWMA of the samples, in nanos (`(3*short + n) / 4`).
    short: u64,
    /// Long EWMA of the samples, in nanos (`(63*long + n) / 64`).
    long: u64,
    /// Consecutive non-queuing samples since the last limit increase;
    /// the recovery counter (S7).
    since_increase: u64,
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
    /// R9/S7 adaptive controller state: `None` when adaptive is off (the
    /// default), `Some` from construction when `Config.adaptive` is set.
    /// Guarded by this same lock; `observe_latency` mutates it and every
    /// enforced capacity check reads its `limit` through
    /// [`Pool::effective_limit`].
    adaptive: Option<AdaptiveState>,
    /// S4 runtime RPM window: `None` when RPM limiting is off (the
    /// configured default, or a runtime `set_max_requests_per_minute(None)`).
    /// Guarded by the same pool lock as everything else; the window's own
    /// limit is atomic inside it, so a limit change is visible immediately.
    rpm: Option<crate::window::SlidingWindow>,
    /// Monotonic lease generation; invalidates stale `Slot` keys.
    next_generation: u64,
    /// Parked waiters (ticket + own signal) in arrival order (S8: the
    /// [`TicketQueue`] — an arena of nodes with a ticket index, the global
    /// ticket-order list and one FIFO list per tier; every per-waiter
    /// operation is O(1)). Tickets are handed out monotonically under this
    /// same lock, so the queue is always sorted by ticket and its front is
    /// the head waiter — the only waiter that may admit (strict FIFO). An
    /// entry leaves the queue when its waiter admits, times out or is
    /// refused, signal included.
    queue: TicketQueue,
    /// S8: min-heap of live lease deadlines with an exact position index —
    /// the lazy reclaim and the blocking paths' wake deadline read it
    /// instead of rescanning `active`.
    deadlines: DeadlineHeap,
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
    /// R9/S6: the adaptive specification (floor, recovery cadence, queue
    /// tolerance) from `Config.adaptive`; `None` when adaptive is off.
    /// Immutable configuration — the runtime state lives in
    /// `PoolState::adaptive`.
    adaptive_spec: Option<crate::AdaptiveSpec>,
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
    /// S4/T2: the monotonic clock every timing decision reads — lease TTL
    /// deadlines, the RPM window's prune and slide edges, the waiter-queue
    /// ages. [`crate::SystemClock`] by default; a test can inject a
    /// manually advanced clock ([`crate::RateLimiter::new_with_clock`]).
    clock: Arc<dyn crate::MonoClock>,
}

impl Pool {
    // S4 added `rate_window` (the runtime RPM setter builds a fresh window
    // when enabling RPM limiting on a limiter configured without it); S4/T2
    // added `clock` (the injectable monotonic clock); the constructor stays
    // a flat parameter list rather than a new struct.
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
        adaptive: Option<crate::AdaptiveSpec>,
        clock: Arc<dyn crate::MonoClock>,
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
        // R9/S7: the adaptive controller starts at the configured limit;
        // the first observed sample seeds its estimators.
        let adaptive_state = adaptive.as_ref().map(|_| AdaptiveState {
            limit: max_concurrent,
            min_rtt: None,
            short: 0,
            long: 0,
            since_increase: 0,
        });
        Self {
            state: Mutex::new(PoolState {
                free: VecDeque::new(),
                active: Vec::new(),
                in_use: 0,
                tier_in_use: vec![0; tier_count],
                tier_reserved,
                adaptive: adaptive_state,
                next_generation: 0,
                queue: TicketQueue::new(tier_count),
                deadlines: DeadlineHeap::new(),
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
            adaptive_spec: adaptive,
            enforced: AtomicBool::new(true),
            sequence: AtomicU64::new(0),
            expired_total: AtomicUsize::new(0),
            admitted_total: AtomicU64::new(0),
            shed_total: AtomicU64::new(0),
            timed_out_total: AtomicU64::new(0),
            shadow_blocked_total: AtomicU64::new(0),
            wait_nanos_total: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
            clock,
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
    /// acquires for (shared or a named class); `now` is the clock's current
    /// instant (S4/T2), recorded as the waiter's start.
    fn register_waiter_locked(
        state: &mut PoolState,
        cost: NonZeroU32,
        tier: usize,
        now: Instant,
    ) -> (u64, Arc<Condvar>, Instant) {
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        let cvar = Arc::new(Condvar::new());
        let started_waiting_at = now;
        state.queue.push_back(
            ticket,
            Waiter {
                ticket,
                cvar: Arc::clone(&cvar),
                started_waiting_at,
                parked: false,
                cost,
                tier,
            },
        );
        (ticket, cvar, started_waiting_at)
    }

    /// Remove a waiter's entry — ticket and its own signal — from the queue
    /// (admission, timeout or exhaustion exit). Caller holds the lock. A
    /// retired entry never leaks: the queue shrinks by exactly one and stays
    /// in ticket order, so the queue can neither leak a stale ticket nor
    /// stall behind one.
    fn retire_ticket_locked(state: &mut PoolState, ticket: u64) {
        // S8: O(1) unlink whatever the entry's position in the queue.
        state.queue.retire(ticket);
    }

    /// Mark this waiter as having parked on its condvar at least once.
    /// Caller holds the lock. Only waiters that actually parked contribute
    /// to `wait_nanos_total`; a waiter registered and admitted immediately
    /// (capacity was free) never parks and contributes zero.
    fn mark_parked_locked(state: &mut PoolState, ticket: u64) {
        // S8: O(1) through the ticket index.
        state.queue.mark_parked(ticket);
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

    /// R9/S8: the effective admission limit — the adaptive `limit` when
    /// adaptive is configured, otherwise the effective `max_concurrent`.
    /// Every enforced capacity check reads this instead of `max_concurrent`,
    /// so a shrunk limit parks admissions at `in_use == limit`. The
    /// class rule keeps computing its reserves from `max_concurrent`
    /// (S8). Caller holds the lock.
    fn effective_limit(&self, state: &PoolState) -> usize {
        match &state.adaptive {
            Some(adaptive) => adaptive.limit,
            None => self.max_concurrent.load(Ordering::Relaxed),
        }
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
    /// may admit.
    ///
    /// S8: evaluated through the per-tier fronts — a tier's FIFO list is in
    /// ticket order, so its front is its earliest waiter, and an admissible
    /// waiter can stand ahead of `ticket` only if some tier's front ticket
    /// is below `ticket` and that tier's class rule holds. O(tiers), never
    /// a scan of the queue ahead of the caller. Caller holds the lock.
    fn ahead_all_class_blocked(&self, state: &PoolState, ticket: u64) -> bool {
        for tier in 0..state.tier_reserved.len() {
            let ahead = state
                .queue
                .tier_front(tier)
                .is_some_and(|front| front.waiter.ticket < ticket);
            if ahead && self.class_rule_holds(state, tier) {
                return false;
            }
        }
        true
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
    ///
    /// S8: the sweep is a per-tier merge, never a scan of the queue. A
    /// waiter's class-blocked status depends only on its tier (the class
    /// rule reads `in_use`, the tier counters and the reserves — all pool
    /// state, none waiter-specific), so each tier is admissible or blocked
    /// as a whole; the merge visits only the admissible tiers' waiters, in
    /// global ticket order, through one cursor per tier advanced in O(1).
    /// The signalled set is exactly the pre-S8 global scan's; the cost is
    /// O(signalled waiters x tiers), independent of queue depth — a deep
    /// class-blocked run is never visited at all.
    fn wake_admissible(&self, state: &PoolState, now: Instant) {
        if state.queue.is_empty() {
            return;
        }
        let tier_count = state.tier_reserved.len();
        // A tier's admissibility is pool state, not waiter state: compute it
        // once per sweep (O(tiers^2), at most 17 tiers).
        let mut tier_ok = vec![false; tier_count];
        for (tier, slot) in tier_ok.iter_mut().enumerate() {
            *slot = self.class_rule_holds(state, tier);
        }
        let mut capacity_left = self.effective_limit(state).saturating_sub(state.in_use);
        let mut budget_left = match &state.rpm {
            Some(window) => window.remaining(now),
            None => usize::MAX,
        };
        // One cursor per admissible tier: the next un-signalled waiter of
        // that tier in ticket order. Blocked tiers get no cursor — their
        // waiters are never visited.
        let mut cursor: Vec<Option<usize>> = vec![None; tier_count];
        for (tier, (ok, cur)) in tier_ok.iter().zip(cursor.iter_mut()).enumerate() {
            if *ok {
                *cur = state.queue.tier_front_idx(tier);
            }
        }
        loop {
            if capacity_left == 0 {
                break;
            }
            // The admissible waiter with the lowest ticket: the merge step,
            // O(tiers).
            let mut best: Option<(usize, usize)> = None; // (tier, node)
            for (tier, cur) in cursor.iter().enumerate() {
                let Some(idx) = *cur else {
                    continue;
                };
                let better = match best {
                    Some((_, best_idx)) => {
                        let node = state.queue.node(idx).expect("cursor node");
                        let best = state.queue.node(best_idx).expect("cursor node");
                        node.waiter.ticket < best.waiter.ticket
                    }
                    None => true,
                };
                if better {
                    best = Some((tier, idx));
                }
            }
            let Some((tier, idx)) = best else {
                // Every admissible tier is exhausted.
                break;
            };
            let node = state.queue.node(idx).expect("cursor node stands");
            let cost = node.waiter.cost.get() as usize;
            if budget_left < cost {
                // Head-of-line: this waiter's cost does not fit the budget;
                // it holds the head position and no waiter behind it can
                // admit either (strict FIFO).
                break;
            }
            capacity_left -= 1;
            budget_left -= cost;
            node.waiter.cvar.notify_one();
            cursor[tier] = node.t_next;
        }
    }

    /// Reclaim zombie leases (held past their deadline), returning their ids
    /// to the free list so the pool stays bounded. Returns the count.
    /// Caller must hold the lock.
    ///
    /// S8: the deadline heap exposes the earliest deadline in O(1) and the
    /// loop pops only the expired leases — cost O(reclaimed x log active),
    /// never a rescan of `active`: a full pool of live leases answers
    /// "nothing expired" in one peek.
    ///
    /// A reclaimed lease is **not** proof the underlying request stopped:
    /// reclaim frees *logical* capacity only. The caller owns the real
    /// timeout of its HTTP request (S5).
    fn reclaim_expired_locked(state: &mut PoolState, now: Instant) -> usize {
        let mut reclaimed = 0;
        while let Some(&(deadline, id, generation)) = state.deadlines.peek() {
            if deadline > now {
                // The earliest live deadline is still in the future: no
                // zombie exists.
                break;
            }
            state.deadlines.pop_min();
            if let Some(slot) = state.active.get_mut(id) {
                if let Some(lease) = slot.as_mut() {
                    if lease.generation == generation && lease.deadline == deadline {
                        let tier = lease.tier;
                        // R8/S3: the reclaimed lease's tier in_use returns
                        // exactly once (a stale drop after this is a no-op).
                        state.tier_in_use[tier] -= 1;
                        *slot = None;
                        state.free.push_back(id);
                        state.in_use -= 1;
                        reclaimed += 1;
                    }
                    // Any mismatch is a stale entry the exact heap
                    // maintenance should not produce; discarding it costs
                    // nothing and touches no counter.
                }
            }
        }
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
        // class rule refuses would have to park like any other. R9/S8: the
        // capacity side reads the effective (adaptive) limit.
        let can_admit_now = state.in_use < self.effective_limit(state)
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
        let deadline = deadline_after(now, ttl);
        let lease = Lease {
            deadline,
            generation,
            tier,
        };
        let id = match state.free.pop_front() {
            Some(id) => {
                state.active[id] = Some(lease);
                id
            }
            None => {
                let id = state.active.len();
                state.active.push(Some(lease));
                id
            }
        };
        // S8: the lease enters the deadline heap with its exact position.
        state.deadlines.push((deadline, id, generation));
        (id, generation)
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
                // S8: the lease leaves the deadline heap exactly once (a
                // stale drop never reaches here — the generation check
                // above already refused it).
                state.deadlines.remove_lease(id);
                // Signal exactly the waiters that could now proceed — each
                // through its own signal — instead of notifying an
                // arbitrary one on a shared condvar.
                Self::wake_admissible(self, &state, self.clock.now());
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

    /// S4/T6: signal every parked waiter whose weighted cost now exceeds
    /// the RPM limit — the grant can never be admitted, so the waiter
    /// retires with `CostTooLarge` on its next check instead of sleeping
    /// until a timeout or the TTL. Rare setter path only: a single bounded
    /// walk of the ticket queue in arrival order (the acquire hot paths
    /// never scan it, and the wake sweep stays a per-tier merge). A signal
    /// can never be lost: it happens under the pool lock, and a waiter
    /// rechecks the state under that same lock just before parking. Caller
    /// holds the lock.
    fn signal_cost_exceeded_waiters_locked(&self, state: &PoolState, limit: usize) {
        state.queue.for_each_in_ticket_order(|node| {
            if node.waiter.cost.get() as usize > limit {
                node.waiter.cvar.notify_one();
            }
        });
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
        // R9/S8: the enforced capacity decision reads the effective
        // (adaptive) limit; `in_use` may still grow past `max_concurrent`
        // here — the documented shadow exception.
        let capacity_full = state.in_use >= self.effective_limit(state);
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

    /// R9/S7: feed one observed request latency into the adaptive
    /// controller. Deterministic and sample-driven — no wall clock — with
    /// saturating arithmetic, so no sample value can overflow the state.
    /// With adaptive off this is a cheap no-op (S7). A limit increase
    /// signals exactly the parked waiters the new capacity admits (no lost
    /// wake); a decrease signals nobody — in-flight leases keep full
    /// semantics and admissions simply stop at the new limit.
    fn observe_latency(&self, latency: Duration) {
        let mut state = Self::lock_state(&self.state);
        let Some(spec) = &self.adaptive_spec else {
            // Adaptive off: a cheap no-op (S7).
            return;
        };
        let Some(adaptive) = state.adaptive.as_mut() else {
            return;
        };
        // R9/S7: the sample clamps to u64 nanos (saturating): `Duration`
        // nanos are u128 on this toolchain, and the controller state is
        // u64; every step below is saturating too.
        let n = u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX);
        let Some(min_rtt) = adaptive.min_rtt else {
            // The first sample seeds the estimators and keeps the limit.
            adaptive.min_rtt = Some(n);
            adaptive.short = n;
            adaptive.long = n;
            return;
        };
        // S7: `min_rtt = min(min_rtt, n)` first — the queuing threshold
        // and the shrink formula both read the updated floor.
        let min_rtt = min_rtt.min(n);
        adaptive.min_rtt = Some(min_rtt);
        adaptive.short = (adaptive.short.saturating_mul(3).saturating_add(n)) / 4;
        adaptive.long = (adaptive.long.saturating_mul(63).saturating_add(n)) / 64;
        // queuing = short > min_rtt + min_rtt * tolerance / 1000 (u128:
        // no overflow for any sample or tolerance).
        let tolerance = u128::from(spec.queue_tolerance_permille);
        let floor = min_rtt as u128 + (min_rtt as u128) * tolerance / 1000;
        if (adaptive.short as u128) > floor {
            // Queuing: shrink per limit * min_rtt / short, floored at
            // min_concurrency, and reset the recovery counter (S7).
            let scaled = (adaptive.limit as u128) * (min_rtt as u128) / (adaptive.short as u128);
            let scaled = usize::try_from(scaled).unwrap_or(usize::MAX);
            adaptive.limit = spec.min_concurrency.max(adaptive.limit.min(scaled));
            adaptive.since_increase = 0;
        } else {
            adaptive.since_increase = adaptive.since_increase.saturating_add(1);
            let max = self.max_concurrent.load(Ordering::Relaxed);
            if adaptive.since_increase >= spec.increase_every as u64 && adaptive.limit < max {
                adaptive.limit += 1;
                adaptive.since_increase = 0;
                // The recovered capacity may admit parked waiters: signal
                // exactly those that could now proceed (no lost wake).
                Self::wake_admissible(self, &state, self.clock.now());
            }
        }
    }

    /// R9/S7-S8: the current effective admission limit.
    fn effective_concurrency(&self) -> usize {
        let state = Self::lock_state(&self.state);
        self.effective_limit(&state)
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
    /// config can be healed here. With adaptive configured, the adaptive
    /// limit is kept inside `[min(min_concurrency, value), value]` (S13):
    /// the floor never exceeds the new max, the limit never exceeds
    /// `max_concurrent`, and raising the max back restores the floor.
    fn set_max_concurrent(&self, value: usize) -> Result<(), crate::ConfigError> {
        if value == 0 {
            return Err(crate::ConfigError::ZeroMaxConcurrent);
        }
        let mut state = Self::lock_state(&self.state);
        self.max_concurrent.store(value, Ordering::Relaxed);
        // R8/S3: the class reserves follow the effective limit.
        state.tier_reserved = compute_tier_reserved(value, &self.class_permille);
        // R9/S8 + S13: the adaptive limit stays inside
        // [min(min_concurrency, value), value] — the floor never exceeds
        // the new max, the limit never exceeds max_concurrent, and raising
        // the max back restores the floor (the controller re-climbs from
        // here on non-queuing samples). With adaptive off this branch
        // never runs, so nothing changes.
        if let Some(adaptive) = state.adaptive.as_mut() {
            let floor = self
                .adaptive_spec
                .as_ref()
                .map_or(0, |spec| spec.min_concurrency)
                .min(value);
            adaptive.limit = adaptive.limit.clamp(floor, value);
        }
        // The setter rejects zero values, so this can only clear a
        // hand-built degenerate config (a zero RPM limit).
        self.never_admits.store(
            state.rpm.as_ref().is_some_and(|window| window.limit() == 0),
            Ordering::Relaxed,
        );
        // Raising the limit frees capacity for parked waiters: signal
        // exactly those that could now proceed. Lowering signals nobody —
        // in-flight leases are untouched and no new admission fits.
        let now = self.clock.now();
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
    /// signals the parked waiters the new budget admits. A lowered (or
    /// newly enabled) limit below a parked waiter's weighted cost retires
    /// that waiter promptly with `CostTooLarge` — the setter signals exactly
    /// those waiters, no debit, no stale ticket (S4/T6). `None` → `Some`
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
        // The limit before the change: the cost-exceeded sweep below runs
        // only when the new budget can leave a parked waiter's cost above
        // it — a strict lowering or a fresh enable (None → Some). A raised
        // or unchanged limit never makes a cost too large (the queue
        // invariant: every live waiter's cost fits the limit it parked
        // under), and `Some` → `None` admits more, never less — so those
        // paths skip the sweep entirely (S4/T6).
        let previous_limit = state.rpm.as_ref().map(|window| window.limit());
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
        // A lowered (or newly enabled) limit can leave a parked waiter's
        // weighted cost above it: the grant can then never be admitted, so
        // signal exactly those waiters — they retire with `CostTooLarge`
        // on their next check instead of sleeping until a timeout or the
        // TTL (S4/T6). Rare setter path only: skipped entirely on a raise,
        // an unchanged limit, a disable, or an empty queue; the acquire and
        // release hot paths never scan the queue.
        let budget_narrowed = match (previous_limit, value) {
            (None, Some(_)) => true,
            (Some(previous), Some(limit)) => limit < previous,
            _ => false,
        };
        if budget_narrowed && !state.queue.is_empty() {
            if let Some(window) = state.rpm.as_ref() {
                let limit = window.limit();
                self.signal_cost_exceeded_waiters_locked(&state, limit);
            }
        }
        // A raised budget may admit parked waiters now; a lowered one
        // simply stops further grants until the window slides.
        let now = self.clock.now();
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
        let now = self.clock.now();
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
        // R9/S8: the capacity check reads the effective (adaptive) limit.
        if state.in_use >= self.effective_limit(&state) {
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
        let now = self.clock.now();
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
            Self::register_waiter_locked(&mut state, cost, tier, now);
        self.waiting.fetch_add(1, Ordering::Relaxed);
        loop {
            let now = self.clock.now();
            let reclaimed = Self::reclaim_expired_locked(&mut state, now);
            self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
            if reclaimed > 0 {
                // This reclaim may have freed capacity for the head waiter
                // even when this caller is not the head.
                Self::wake_admissible(self, &state, now);
            }
            // S4/T6: the RPM limit can be lowered at runtime below this
            // waiter's cost (or RPM limiting enabled with a limit under it):
            // the grant can then never be admitted. Retire promptly with
            // `CostTooLarge` carrying the current limit and the cost — no
            // debit, no stale ticket, no sleeping until a timeout or the
            // TTL. The RPM setter signals exactly these waiters, so the
            // retirement is prompt; the entry check above covers a limit
            // already too low at registration. Degenerate configurations
            // (`never_admits`) keep surfacing `Exhausted` below.
            if let Some(err) = self.cost_too_large_error(&state, cost) {
                Self::retire_ticket_locked(&mut state, ticket);
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                Self::wake_admissible(self, &state, now);
                return Err(crate::AcquireError::CostTooLarge(err));
            }
            // Strict FIFO: only the head ticket may admit. A caller that is
            // not the head waits its turn even when capacity is free. With
            // classes configured (R8/S5) a waiter blocked only by its own
            // class's share is skipped by later admissible waiters, while a
            // waiter blocked by total capacity or by the rate budget still
            // holds the head position. R9/S8: the capacity side reads the
            // effective (adaptive) limit.
            let is_head = state.queue.head_ticket().is_some_and(|t| t == ticket);
            let position_ok = if state.tier_reserved.len() <= 1 {
                is_head
            } else {
                self.class_rule_holds(&state, tier) && self.ahead_all_class_blocked(&state, ticket)
            };
            if position_ok && state.in_use < self.effective_limit(&state) {
                let admissible = match &state.rpm {
                    Some(window) => window.try_record_weighted(now, cost.get()),
                    None => true,
                };
                if admissible {
                    // R7: check whether this waiter actually parked before
                    // retiring its entry (the entry leaves the queue with
                    // the admission). An immediate admit (capacity was
                    // free) never parked and contributes zero parked time.
                    let was_parked = state.queue.was_parked(ticket);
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
        let now = self.clock.now();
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
            Self::register_waiter_locked(&mut state, cost, tier, now);
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let caller_deadline = self.clock.now().checked_add(timeout);
        loop {
            let now = self.clock.now();
            let reclaimed = Self::reclaim_expired_locked(&mut state, now);
            self.expired_total.fetch_add(reclaimed, Ordering::Relaxed);
            if reclaimed > 0 {
                Self::wake_admissible(self, &state, now);
            }
            // S4/T6: the RPM limit can be lowered at runtime below this
            // waiter's cost (or RPM limiting enabled with a limit under it):
            // the grant can then never be admitted. Retire promptly with
            // `CostTooLarge` carrying the current limit and the cost — no
            // debit, no stale ticket, no sleeping until the caller's
            // deadline. The RPM setter signals exactly these waiters, so the
            // retirement is prompt; the entry check above covers a limit
            // already too low at registration. Degenerate configurations
            // (`never_admits`) keep surfacing `Exhausted` below.
            if let Some(err) = self.cost_too_large_error(&state, cost) {
                Self::retire_ticket_locked(&mut state, ticket);
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                Self::wake_admissible(self, &state, now);
                return Err(crate::AcquireError::CostTooLarge(err));
            }
            // R8/S5: with classes configured a waiter blocked only by its
            // own class's share is skipped by later admissible waiters;
            // a waiter blocked by total capacity or by the rate budget
            // still holds the head position. R9/S8: the capacity side
            // reads the effective (adaptive) limit.
            let is_head = state.queue.head_ticket().is_some_and(|t| t == ticket);
            let position_ok = if state.tier_reserved.len() <= 1 {
                is_head
            } else {
                self.class_rule_holds(&state, tier) && self.ahead_all_class_blocked(&state, ticket)
            };
            if position_ok && state.in_use < self.effective_limit(&state) {
                let admissible = match &state.rpm {
                    Some(window) => window.try_record_weighted(now, cost.get()),
                    None => true,
                };
                if admissible {
                    // R7: check whether this waiter actually parked before
                    // retiring its entry (the entry leaves the queue with
                    // the admission). An immediate admit (capacity was
                    // free) never parked and contributes zero parked time.
                    let was_parked = state.queue.was_parked(ticket);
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
    /// S8: the lease side is the deadline heap's O(1) peek, never a rescan
    /// of `active`.
    fn next_wake(state: &PoolState, now: Instant, cost: NonZeroU32) -> Option<Instant> {
        let lease_wait = state.deadlines.peek().map(|&(deadline, _, _)| deadline);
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
        let now = self.clock.now();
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
        let now = self.clock.now();
        state
            .active
            .iter()
            .flatten()
            .filter(|lease| lease.deadline <= now)
            .count()
    }

    /// R10/S6 admission probe: what a cost-1 `try_acquire` would decide
    /// right now, under the acquire paths' precedence — parked waiters, full
    /// capacity or the class rule refusing the shared tier mean
    /// [`crate::Admission::Busy`]; otherwise an exhausted rate budget means
    /// [`crate::Admission::RateLimited`] carrying the exact earliest slide
    /// edge for a cost-1 grant; otherwise [`crate::Admission::Ready`].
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
        let now = self.clock.now();
        let state = Self::lock_state(&self.state);
        // Precedence, exactly as the acquire paths ask it: a parked waiter,
        // full capacity or the class rule refusing the shared tier blocks
        // admission first; the rate budget is the last gate before Ready.
        // R9/S8: the capacity side reads the effective (adaptive) limit.
        // S4/T6: the class rule is the same one `try_acquire` applies to the
        // shared tier, so the probe never reports Ready for a tier the
        // authoritative path would refuse (with no classes configured it
        // reduces to the plain capacity check).
        if !state.queue.is_empty()
            || state.in_use >= self.effective_limit(&state)
            || !self.class_rule_holds(&state, TIER_SHARED)
        {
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
        let now = self.clock.now();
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
        let now = self.clock.now();
        let state = Self::lock_state(&self.state);
        let active = state.in_use;
        // R7 `oldest_wait`: the head parked waiter's age right now, read
        // under the same pool lock — `None` when nobody is parked.
        let oldest_wait = state
            .queue
            .head_started_waiting_at()
            .map(|started| now.saturating_duration_since(started));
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
        // R9/S8: the effective limit is the adaptive `limit` when adaptive
        // is on, `max_concurrent` otherwise; `available` is it minus the
        // active leases, saturating.
        let concurrency_limit = self.effective_limit(&state);
        drop(state);
        crate::Stats {
            active,
            concurrency_limit,
            max_concurrent,
            available: concurrency_limit.saturating_sub(active),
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
            .field("adaptive", &state.adaptive)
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
    // S4/T2 added `clock` (see `Pool::new`): `new` keeps its signature and
    // wires the default `SystemClock`; `with_clock` injects one.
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
        adaptive: Option<crate::AdaptiveSpec>,
    ) -> Self {
        Self::with_clock(
            max_concurrent,
            slot_ttl,
            rpm,
            rate_window,
            max_waiters,
            mode,
            enforce_permille,
            classes,
            adaptive,
            Arc::new(crate::SystemClock),
        )
    }

    /// S4/T2: the full constructor with an injectable monotonic clock
    /// (see [`Pool::new`]).
    #[allow(clippy::too_many_arguments)]
    pub fn with_clock(
        max_concurrent: usize,
        slot_ttl: Duration,
        rpm: Option<crate::window::SlidingWindow>,
        rate_window: Duration,
        max_waiters: Option<usize>,
        mode: crate::Mode,
        enforce_permille: u16,
        classes: Vec<crate::ClassSpec>,
        adaptive: Option<crate::AdaptiveSpec>,
        clock: Arc<dyn crate::MonoClock>,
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
            adaptive,
            clock,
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

    /// R9/S7: feed one observed request latency into the adaptive
    /// controller (see [`Pool::observe_latency`]). With adaptive off a
    /// cheap no-op.
    pub fn observe_latency(&self, latency: Duration) {
        self.pool.observe_latency(latency);
    }

    /// R9/S7-S8: the current effective admission limit (see
    /// [`Pool::effective_concurrency`]).
    pub fn effective_concurrency(&self) -> usize {
        self.pool.effective_concurrency()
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

    /// Test-only hook (S4 audit hardening): poison the pool state mutex by
    /// panicking while holding its guard, so the recovery tests
    /// (`tests/poison_tests.rs`) can pin the `PoisonError::into_inner`
    /// tolerance in [`Pool::lock_state`]. Never called by the crate itself;
    /// the panic is the mechanism, not a bug.
    #[doc(hidden)]
    pub(crate) fn poison_pool_lock_for_tests(&self) -> ! {
        let _guard = Pool::lock_state(&self.pool.state);
        panic!("rate-limiter test hook: poisoned the pool lock");
    }

    /// Test-only hook (S4 audit hardening): poison the RPM window's state
    /// mutex. The window lives behind the pool lock, so the pool guard is
    /// necessarily held while the window lock is taken — both interior
    /// mutexes end up poisoned; the window tolerance (`src/window.rs`) is
    /// the one under test, and the pool tolerance is pinned separately by
    /// [`Self::poison_pool_lock_for_tests`]. Never called by the crate
    /// itself; the panic is the mechanism, not a bug.
    #[doc(hidden)]
    pub(crate) fn poison_window_lock_for_tests(&self) -> ! {
        let state = Pool::lock_state(&self.pool.state);
        let window = state
            .rpm
            .as_ref()
            .expect("test hook: RPM limiting must be configured");
        window.poison_lock_for_tests()
    }
}

#[cfg(test)]
mod queue_cost_probe {
    //! S8 (F4) queue-depth probe: the per-operation cost of the waiter queue
    //! is independent of queue depth.
    //!
    //! The public-API deep-queue dimension cannot be measured safely on this
    //! host: thousands of parked threads kernel-panicked it twice (see
    //! `tests/benchmarks.rs`), so this probe builds the deep queue through
    //! the pool's own registration path — queue entries without parked
    //! threads, the host thread budget untouched — and pins the per-operation
    //! cost of the four operations the audit (finding F4) flagged:
    //! retirement (`retire_ticket_locked`), park marking
    //! (`mark_parked_locked`), the wake sweep (`wake_admissible`) and the lazy
    //! reclaim scan inside every acquire (`reclaim_expired_locked`). Each
    //! phase asserts a generous order-of-magnitude bound: the pre-S8
    //! implementation is quadratic in the queue depth (seconds to minutes at
    //! these sizes) and fails every bound; the post-S8 implementation runs
    //! each phase in milliseconds, far inside every bound.
    //!
    //! The wake semantics stay pinned by the public suite (`fairness_tests.rs`,
    //! `class_tests.rs`, `weighted_cost_tests.rs`); this probe pins cost only,
    //! plus the structural invariants an operation must not disturb.
    use super::*;
    use std::time::Instant;

    /// Queue depth every phase builds: 100,000 entries.
    const DEPTH: usize = 100_000;
    /// Wake rounds over the deep class-blocked run (phase 3).
    const WAKE_ROUNDS: usize = 5_000;
    /// Refusing acquires over the full deep pool (phase 4).
    const REFUSE_ROUNDS: usize = 20_000;
    /// Lease capacity of the deep pool (phase 4).
    const DEEP_CAPACITY: usize = 100_000;

    /// The cost-1 grant every pre-cost API call uses (R2/S3).
    fn cost_one() -> NonZeroU32 {
        NonZeroU32::new(1).expect("1 is a valid NonZeroU32")
    }

    /// Build `depth` queue entries through the pool's own registration path
    /// (`Pool::register_waiter_locked`): entries only, no thread parks on
    /// them, so the host thread budget stays untouched.
    fn build_deep_queue(pool: &Pool, tier: usize, depth: usize) -> Vec<u64> {
        let mut state = Pool::lock_state(&pool.state);
        (0..depth)
            .map(|_| {
                let (ticket, _cvar, _started) =
                    Pool::register_waiter_locked(&mut state, cost_one(), tier, Instant::now());
                ticket
            })
            .collect()
    }

    /// Phase 1 — retirement churn: retiring the whole deep queue must be
    /// constant per entry, in the worst retirement order. The pre-S8 queue
    /// located each ticket with a linear scan and shifted the deque on removal
    /// (`VecDeque::remove` + `make_contiguous`); retiring in reverse order —
    /// a realistic worst case: timed-out tail waiters retire first — made
    /// every retirement scan the whole queue (O(depth²) for the drain).
    /// The post-S8 queue unlinks each entry in O(1) whatever the order.
    #[test]
    fn retiring_the_whole_deep_queue_is_constant_per_entry() {
        let sem = Semaphore::new(
            4,
            Duration::from_secs(300),
            None,
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![],
            None,
        );
        let tickets = build_deep_queue(&sem.pool, TIER_SHARED, DEPTH);

        let start = Instant::now();
        {
            let mut state = Pool::lock_state(&sem.pool.state);
            for ticket in tickets.iter().rev() {
                Pool::retire_ticket_locked(&mut state, *ticket);
            }
        }
        let elapsed = start.elapsed();
        println!("retiring {DEPTH} queue entries: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(500),
            "retiring {DEPTH} queue entries took {elapsed:?}; the per-entry \n\
             cost must be independent of queue depth (S8/F4)"
        );

        // The queue drained exactly: every entry gone, nothing leaked.
        let state = Pool::lock_state(&sem.pool.state);
        assert!(state.queue.is_empty(), "the queue must drain exactly");
        assert_eq!(state.queue.len(), 0);
    }

    /// Phase 2 — park-marking churn: marking the whole deep queue parked must
    /// be constant per entry. The pre-S8 queue found each waiter with a
    /// linear scan (O(depth) per mark); the post-S8 queue indexes tickets.
    #[test]
    fn marking_the_whole_deep_queue_parked_is_constant_per_entry() {
        let sem = Semaphore::new(
            4,
            Duration::from_secs(300),
            None,
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![],
            None,
        );
        let tickets = build_deep_queue(&sem.pool, TIER_SHARED, DEPTH);

        let start = Instant::now();
        {
            let mut state = Pool::lock_state(&sem.pool.state);
            for ticket in &tickets {
                Pool::mark_parked_locked(&mut state, *ticket);
            }
        }
        let elapsed = start.elapsed();
        println!("marking {DEPTH} queue entries parked: {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "marking {DEPTH} queue entries parked took {elapsed:?}; the \n\
             per-entry cost must be independent of queue depth (S8/F4)"
        );

        // Every entry stands: marking never removes anything.
        let state = Pool::lock_state(&sem.pool.state);
        assert_eq!(state.queue.len(), DEPTH);
    }

    /// Phase 3 — wake sweep over a deep class-blocked run: a wake must skip a
    /// whole run of class-blocked waiters without visiting it. max_concurrent
    /// 10, class "a" reserves 500‰ -> 5 slots; the reserve is filled, so
    /// capacity is free (5 of 10) but every tier-"a" waiter is class-blocked
    /// (5 + 1 + unused shared reserve 5 = 11 > 10). The pre-S8 sweep rescanned
    /// the whole queue on every wake; the post-S8 sweep never visits a
    /// class-blocked tier.
    #[test]
    fn waking_over_a_deep_class_blocked_run_is_constant_per_round() {
        let sem = Semaphore::new(
            10,
            Duration::from_secs(300),
            None,
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![crate::ClassSpec {
                name: "a".to_string(),
                reserved_permille: 500,
            }],
            None,
        );
        let tier = sem.class_tier("a").expect("class a");
        // Fill the class reserve: the held leases keep every tier-"a"
        // waiter class-blocked while capacity stays free.
        let mut held: Vec<Slot> = (0..5)
            .map(|_| {
                sem.try_acquire_class(tier, cost_one())
                    .expect("class a slot")
            })
            .collect();
        assert_eq!(held.len(), 5);
        let _tickets = build_deep_queue(&sem.pool, tier, DEPTH);

        let start = Instant::now();
        {
            let state = Pool::lock_state(&sem.pool.state);
            for _ in 0..WAKE_ROUNDS {
                Pool::wake_admissible(&sem.pool, &state, Instant::now());
            }
        }
        let elapsed = start.elapsed();
        println!("{WAKE_ROUNDS} wake rounds over a {DEPTH}-deep class-blocked run: {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(1),
            "{WAKE_ROUNDS} wake rounds over a {DEPTH}-deep class-blocked run \n\
             took {elapsed:?}; a wake must not scan a class-blocked run \n\
             proportional to its depth (S8/F4)"
        );

        // Semantics intact: nobody admitted, nobody left the queue, the
        // reserve leases stand.
        {
            let state = Pool::lock_state(&sem.pool.state);
            assert_eq!(state.queue.len(), DEPTH, "the blocked run stands");
            assert_eq!(state.in_use, 5, "the class reserve is untouched");
        }

        // Free one reserve slot: the head waiter becomes admissible and the
        // release's wake signals it — the run is no longer skipped wholesale.
        // (No thread parks on these entries, so the signal is unobserved;
        // the structural invariant is that the queue stands until admission.)
        // The guard above is scoped: the release re-locks the pool.
        drop(held.pop());
        let state = Pool::lock_state(&sem.pool.state);
        assert_eq!(state.in_use, 4, "the released slot returned");
        assert_eq!(state.queue.len(), DEPTH, "entries leave only on admission");
    }

    /// Phase 4 — the lazy reclaim inside acquire: with a full pool of live
    /// leases (nothing expired), the reclaim every acquire path runs must
    /// answer "nothing expired" in constant time — the deadline heap's peek —
    /// instead of rescanning every active lease. The pre-S8 code scanned the
    /// whole `active` vec on every acquire; the post-S8 code peeks the heap.
    #[test]
    fn the_lazy_reclaim_inside_acquire_is_constant_when_nothing_expired() {
        let sem = Semaphore::new(
            DEEP_CAPACITY,
            Duration::from_secs(300),
            None,
            Duration::from_secs(60),
            None,
            crate::Mode::Enforce,
            1000,
            vec![],
            None,
        );
        let held: Vec<Slot> = (0..DEEP_CAPACITY)
            .map(|_| sem.try_acquire(cost_one()).expect("deep pool slot"))
            .collect();
        assert_eq!(held.len(), DEEP_CAPACITY);

        let start = Instant::now();
        for _ in 0..REFUSE_ROUNDS {
            // Capacity is full: every refusing acquire runs the lazy reclaim
            // (the operation under measurement) before the capacity check.
            assert!(sem.try_acquire(cost_one()).is_none(), "capacity is full");
        }
        let elapsed = start.elapsed();
        println!(
            "{REFUSE_ROUNDS} refusing acquires over a {DEEP_CAPACITY}-deep live pool: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "{REFUSE_ROUNDS} refusing acquires over a {DEEP_CAPACITY}-deep \n\
             live pool took {elapsed:?}; the lazy reclaim must not rescan \n\
             every active lease per acquire (S8/F4)"
        );

        assert_eq!(sem.stats().active, DEEP_CAPACITY, "the pool stands");
        // The deep pool drains: every release is exact (generation guard and
        // the deadline heap stay consistent across 100k leases).
        drop(held);
        assert_eq!(sem.stats().active, 0, "every lease released exactly");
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
            None,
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
            None,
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
            None,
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
                None,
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
                None,
            );
            assert!(matches!(
                sem.acquire(cost_one()),
                Err(crate::AcquireError::Exhausted(_))
            ));
        }
    }
}
