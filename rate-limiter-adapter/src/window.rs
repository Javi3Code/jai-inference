//! Exact sliding-window rate limiter with weighted costs (units per window).
//!
//! Keeps a `VecDeque` of `(Instant, weight)` grants plus the running sum of
//! their weights (S5/F5); an entry leaves the window `window` after it was
//! recorded. `Config.max_requests_per_minute` is a budget of units per
//! window: a grant of cost `c` is admitted only when the sum of the weights
//! still inside the window plus `c` does not exceed the limit. The sum is
//! maintained on every grant (add) and every expiry (subtract), so the
//! reads (`used`, `remaining`, the stats and rate-limit snapshots) and the
//! refusal checks are O(1) — no full scan of the deque under the lock.
//! Every weight is at least 1, so the entry count — and therefore the
//! memory — stays bounded by `limit`. Zero dependencies, one short mutex
//! critical section per call.
//!
//! # Fairness
//!
//! The window itself admits whichever caller reaches it first; it keeps no
//! queue of its own. Ordering lives in the pool: its strict FIFO ticket
//! queue decides which waiter may reach the window (see the crate docs), so
//! a fair waiter blocked only by the rate budget holds the head position and
//! the window's finite slide edges (`next_admissible_at`)
//! guarantee it wakes and admits — the composition cannot deadlock.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Shared sliding window counter: the grants inside the window as
/// `(recorded at, weight)`, oldest first (timestamps are monotonic, so the
/// deque order is also expiry order), plus the running sum of their weights
/// (S5/F5 — see [`WindowState`]).
pub(crate) struct SlidingWindow {
    state: Mutex<WindowState>,
    /// S4 runtime limit: the budget of units per window, changeable at
    /// runtime via [`SlidingWindow::set_limit`]. Atomic so a limit change
    /// is visible to every reader immediately; the grants themselves stay
    /// behind the mutex above.
    limit: AtomicUsize,
    window: Duration,
}

/// The window's mutable state under one mutex: the grants deque plus the
/// running sum of their weights. The sum is maintained on every grant (add)
/// and every expiry (subtract) inside the same critical section, so every
/// read of the budget is O(1) instead of a full scan of the deque; the unit
/// tests pin that the sum always equals the full re-sum of the deque.
struct WindowState {
    grants: VecDeque<(Instant, u32)>,
    /// Running sum of the weights of the grants inside `grants`.
    used: usize,
}

impl SlidingWindow {
    /// Create a window admitting at most `limit` units of weight per
    /// `window`.
    ///
    /// `limit` must be at least 1: a zero limit is permanently full
    /// (`try_record_weighted` always refuses and `next_free_at` is always
    /// `None`), so a pool configured with one could never admit a request.
    /// The crate's `validate` rejects `Some(0)` before any window is built.
    pub(crate) fn new(limit: usize, window: Duration) -> Self {
        Self {
            state: Mutex::new(WindowState {
                grants: VecDeque::with_capacity(limit),
                used: 0,
            }),
            limit: AtomicUsize::new(limit),
            window,
        }
    }

    /// S4 runtime limit setter: change the admission limit (units of weight
    /// per window) at runtime. The grants already inside the window are
    /// kept: a lowered limit simply makes the window full for further
    /// grants until they slide out (`remaining` saturates to 0), and a
    /// raised limit admits immediately. `limit` must be at least 1 — the
    /// pool's setters reject `Some(0)` before reaching here, exactly like
    /// the builder.
    pub(crate) fn set_limit(&self, limit: usize) {
        self.limit.store(limit, Ordering::Relaxed);
    }

    /// Acquire the state lock, recovering the guard even if the mutex
    /// was poisoned: one panic while locked must not brick every later call.
    fn lock(state: &Mutex<WindowState>) -> MutexGuard<'_, WindowState> {
        state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Test-only hook (S4 audit hardening): poison this window's state
    /// mutex by panicking while holding its guard, so the recovery tests
    /// (`tests/poison_tests.rs`) can pin the `PoisonError::into_inner`
    /// tolerance above. Never called by the crate itself; the panic is the
    /// mechanism, not a bug.
    #[doc(hidden)]
    pub(crate) fn poison_lock_for_tests(&self) -> ! {
        let _guard = Self::lock(&self.state);
        panic!("rate-limiter test hook: poisoned the window lock");
    }

    /// Drop grants that have left the window, subtracting each leaving
    /// weight from the running sum (S5). Caller holds the lock.
    fn prune_locked(state: &mut WindowState, now: Instant, window: Duration) {
        while let Some(&(front, weight)) = state.grants.front() {
            if now.saturating_duration_since(front) >= window {
                state.grants.pop_front();
                state.used = state.used.saturating_sub(weight as usize);
            } else {
                break;
            }
        }
    }

    /// Try to record a grant of `cost` units at `now`. Returns false when
    /// the summed weight inside the window plus `cost` would exceed the
    /// limit (the window is full for that cost).
    ///
    /// The running sum is only touched on the admitting path: a refused
    /// grant spends nothing and leaves the sum unchanged.
    pub(crate) fn try_record_weighted(&self, now: Instant, cost: u32) -> bool {
        let mut state = Self::lock(&self.state);
        Self::prune_locked(&mut state, now, self.window);
        // Weights are bounded by `limit` and every recorded sum fits it, so
        // the addition cannot overflow in practice; the saturating forms
        // keep the pathological case (a hand-built window, bypassing the
        // crate's validation) from panicking either.
        if state.used.saturating_add(cost as usize) > self.limit.load(Ordering::Relaxed) {
            return false;
        }
        state.grants.push_back((now, cost));
        state.used = state.used.saturating_add(cost as usize);
        true
    }

    /// Earliest instant at which a grant of `cost` units could be recorded,
    /// or `None` when such a grant is admissible right now (the summed
    /// weight inside the window already leaves room for `cost`).
    ///
    /// Grants leave the window in recording order, so the first `k` entries
    /// are the ones that free weight first: the smallest `k` whose prefix
    /// weight reaches `needed` decides the edge — the `k`-th entry's
    /// `recorded_at + window` is the earliest instant the budget fits
    /// `cost`. Returns `None` when no prefix can ever reach `needed`
    /// (only reachable for a zero limit or a cost above the limit, both
    /// excluded upstream), and in the pathological `Instant` overflow case.
    pub(crate) fn next_admissible_at(&self, now: Instant, cost: u32) -> Option<Instant> {
        let mut state = Self::lock(&self.state);
        Self::prune_locked(&mut state, now, self.window);
        let remaining = self
            .limit
            .load(Ordering::Relaxed)
            .saturating_sub(state.used);
        if remaining >= cost as usize {
            return None; // a grant of `cost` fits right now
        }
        let needed = cost as usize - remaining; // weight that must leave
        let mut prefix = 0usize;
        for &(at, weight) in state.grants.iter() {
            prefix = prefix.saturating_add(weight as usize);
            if prefix >= needed {
                return at.checked_add(self.window);
            }
        }
        None // unreachable for a validated window with cost <= limit
    }

    /// Number of units of weight still admissible at `now` (prunes first).
    /// Used by the pool's wake accounting: a release or reclaim may wake at
    /// most as many waiters as the remaining budget and their costs allow.
    pub(crate) fn remaining(&self, now: Instant) -> usize {
        let mut state = Self::lock(&self.state);
        Self::prune_locked(&mut state, now, self.window);
        self.limit
            .load(Ordering::Relaxed)
            .saturating_sub(state.used)
    }

    /// Whether a grant of `cost` units fits the budget at `now` (prunes
    /// first): the summed weight inside the window plus `cost` does not
    /// exceed the limit.
    pub(crate) fn fits(&self, now: Instant, cost: u32) -> bool {
        self.remaining(now) >= cost as usize
    }

    /// Summed weight of the grants currently inside the window at `now`
    /// (prunes first). Identical to the grant count when every cost is 1.
    /// Used by the stats snapshot. Reads the running sum (S5): O(1), no
    /// scan of the deque.
    pub(crate) fn used(&self, now: Instant) -> usize {
        let mut state = Self::lock(&self.state);
        Self::prune_locked(&mut state, now, self.window);
        state.used
    }

    /// The effective admission limit (units of weight per window): the
    /// configured bound or the value a runtime [`SlidingWindow::set_limit`]
    /// set.
    pub(crate) fn limit(&self) -> usize {
        self.limit.load(Ordering::Relaxed)
    }

    /// The configured window length.
    pub(crate) fn window(&self) -> Duration {
        self.window
    }

    /// Time until the earliest grant inside the window leaves it — the
    /// instant a new unit of budget frees — or `None` when the window holds
    /// no grant at `now` (prunes first).
    ///
    /// Grants leave the window in recording order and the deque is ordered by
    /// recording instant, so the front entry is the earliest to leave: its
    /// `recorded_at + window` is the edge, and `window - elapsed` is exactly
    /// that edge minus `now` without any `Instant` arithmetic that could
    /// overflow. Pruning guarantees the front's elapsed time is below the
    /// window, so the subtraction always yields a positive duration; the
    /// saturating forms keep the pathological hand-built-window case (a zero
    /// limit or an overflowed instant) from panicking.
    pub(crate) fn reset_after(&self, now: Instant) -> Option<Duration> {
        let mut state = Self::lock(&self.state);
        Self::prune_locked(&mut state, now, self.window);
        let &(front, _) = state.grants.front()?;
        let elapsed = now.saturating_duration_since(front);
        self.window.checked_sub(elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Offset helper: `base + delta`, failing only on pathological values.
    fn at(base: Instant, delta: Duration) -> Instant {
        base.checked_add(delta).expect("test offsets are small")
    }

    const W: Duration = Duration::from_secs(10);

    #[test]
    fn grant_exactly_at_window_edge_is_admitted() {
        // Prune compares `now - front >= window`, so a grant recorded exactly
        // at `front + window` leaves the window and admits the new grant.
        let w = SlidingWindow::new(1, W);
        let t0 = Instant::now();
        assert!(w.try_record_weighted(t0, 1));
        let edge = at(t0, W);
        assert!(
            w.try_record_weighted(edge, 1),
            "grant exactly at front+window is admitted"
        );
        assert_eq!(w.used(edge), 1);
    }

    #[test]
    fn grant_one_nanosecond_before_window_edge_is_rate_limited() {
        let w = SlidingWindow::new(1, W);
        let t0 = Instant::now();
        assert!(w.try_record_weighted(t0, 1));
        let almost = at(t0, W - Duration::from_nanos(1));
        assert!(
            !w.try_record_weighted(almost, 1),
            "one nanosecond before the edge the timestamp is still in the window"
        );
        assert_eq!(w.used(almost), 1);
        // One nanosecond later the same grant is admitted.
        assert!(w.try_record_weighted(at(t0, W), 1));
    }

    #[test]
    fn window_exhaustion_blocks_until_prune() {
        let w = SlidingWindow::new(2, W);
        let t0 = Instant::now();
        assert!(w.try_record_weighted(t0, 1));
        assert!(w.try_record_weighted(at(t0, Duration::from_secs(5)), 1));
        let full = at(t0, Duration::from_secs(6));
        assert!(
            !w.try_record_weighted(full, 1),
            "third grant in a full window is refused"
        );
        // The next admissible instant (cost 1) is exactly front + window of
        // the oldest grant.
        assert_eq!(w.next_admissible_at(full, 1), Some(at(t0, W)));
        assert!(!w.try_record_weighted(at(t0, W - Duration::from_nanos(1)), 1));
        assert!(
            w.try_record_weighted(at(t0, W), 1),
            "window admits again at the edge"
        );
    }

    #[test]
    fn prune_removes_only_timestamps_that_left_the_window() {
        let w = SlidingWindow::new(3, W);
        let t0 = Instant::now();
        let t1 = at(t0, Duration::from_secs(3));
        assert!(w.try_record_weighted(t0, 1));
        assert!(w.try_record_weighted(t1, 1));

        // At t0+12s: t0 left (12s >= 10s), t1 is still inside (9s < 10s).
        assert_eq!(w.used(at(t0, Duration::from_secs(12))), 1);
        // At t0+13s: t1 left too (10s >= 10s); nothing is in the window.
        let now = at(t0, Duration::from_secs(13));
        assert_eq!(w.used(now), 0);
        assert_eq!(
            w.next_admissible_at(now, 1),
            None,
            "empty window admits immediately"
        );
    }

    #[test]
    fn limit_accessor_reports_the_configured_bound() {
        let w = SlidingWindow::new(7, W);
        assert_eq!(w.limit(), 7);
    }

    #[test]
    fn weighted_grants_admit_only_while_the_sum_fits() {
        // Limit 5: cost 3 then cost 2 fills it exactly; any further weight
        // is refused until a grant leaves the window.
        let w = SlidingWindow::new(5, W);
        let t0 = Instant::now();
        assert!(w.try_record_weighted(t0, 3));
        assert!(w.try_record_weighted(at(t0, Duration::from_secs(1)), 2));
        assert_eq!(w.used(at(t0, Duration::from_secs(2))), 5);
        assert_eq!(w.remaining(at(t0, Duration::from_secs(2))), 0);
        assert!(!w.fits(at(t0, Duration::from_secs(2)), 1));
        assert!(!w.try_record_weighted(at(t0, Duration::from_secs(2)), 1));
        // The first grant leaves at t0+W: the window takes cost 1 again.
        let edge = at(t0, W);
        assert!(
            w.try_record_weighted(edge, 1),
            "the slid window takes cost 1"
        );
        assert_eq!(w.used(edge), 3, "cost 2 plus the new cost 1");
    }

    #[test]
    fn mixed_weights_sum_exactly() {
        let w = SlidingWindow::new(9, W);
        let t0 = Instant::now();
        assert!(w.try_record_weighted(t0, 3));
        assert!(w.try_record_weighted(at(t0, Duration::from_secs(1)), 4));
        assert_eq!(w.used(at(t0, Duration::from_secs(2))), 7);
        assert_eq!(w.remaining(at(t0, Duration::from_secs(2))), 2);
        assert!(w.fits(at(t0, Duration::from_secs(2)), 2));
        assert!(!w.fits(at(t0, Duration::from_secs(2)), 3));
    }

    #[test]
    fn next_admissible_at_reports_none_when_the_budget_already_fits() {
        let w = SlidingWindow::new(4, W);
        let t0 = Instant::now();
        assert!(w.try_record_weighted(t0, 2));
        let now = at(t0, Duration::from_secs(1));
        // Remaining 2 >= cost 1 and >= cost 2: admissible right now.
        assert_eq!(w.next_admissible_at(now, 1), None);
        assert_eq!(w.next_admissible_at(now, 2), None);
        // Cost 3 needs one more unit: the earliest edge is the first grant's.
        assert_eq!(w.next_admissible_at(now, 3), Some(at(t0, W)));
    }

    /// S5 invariant: the running weight sum equals the full re-sum of the
    /// grants after every mutation and read path — a grant adds its cost, an
    /// expiry subtracts the leaving weight, refusals and reads change
    /// nothing, and a runtime limit change never touches the sum.
    #[test]
    fn running_sum_equals_the_full_resum_after_every_step() {
        /// Full re-sum under the lock, pruned to `now` first — the reference
        /// value the running sum must always match, asserted in place.
        fn resum(w: &SlidingWindow, now: Instant) -> usize {
            let mut state = w.state.lock().unwrap_or_else(PoisonError::into_inner);
            SlidingWindow::prune_locked(&mut state, now, w.window);
            let sum = state
                .grants
                .iter()
                .map(|&(_, weight)| weight as usize)
                .fold(0usize, usize::saturating_add);
            assert_eq!(state.used, sum, "running sum drifted from the full re-sum");
            sum
        }

        let w = SlidingWindow::new(7, W);
        let t0 = Instant::now();

        assert!(w.try_record_weighted(t0, 3));
        assert_eq!(resum(&w, t0), 3);

        assert!(w.try_record_weighted(at(t0, Duration::from_secs(1)), 4));
        assert_eq!(resum(&w, at(t0, Duration::from_secs(1))), 7);

        // Full (7 = limit): the refusal spends nothing, the sum stays put.
        assert!(!w.try_record_weighted(at(t0, Duration::from_secs(2)), 1));
        assert_eq!(resum(&w, at(t0, Duration::from_secs(2))), 7);

        // At t0+W the first grant (weight 3) leaves: the sum drops by 3 and
        // the window takes a cost-1 grant (4 + 1 <= 7).
        let slid = at(t0, W);
        assert!(w.try_record_weighted(slid, 1));
        assert_eq!(resum(&w, slid), 5);

        // Reads prune and must agree with the running sum at every instant:
        // at t0+11s the weight-4 grant leaves (elapsed 10s >= W), leaving
        // only the weight-1 grant.
        let t11 = at(t0, Duration::from_secs(11));
        assert_eq!(w.used(t11), 1);
        assert_eq!(resum(&w, t11), 1);

        // At t0+20s the last grant leaves: the window reads empty again.
        let t20 = at(t0, Duration::from_secs(20));
        assert_eq!(w.used(t20), 0);
        assert_eq!(resum(&w, t20), 0);
        assert_eq!(w.remaining(t20), 7);

        // A runtime limit change never touches the sum: the grants stay,
        // the remaining budget saturates below the new (lower) limit.
        let t21 = at(t0, Duration::from_secs(21));
        assert!(w.try_record_weighted(t21, 2));
        w.set_limit(1);
        assert_eq!(w.used(t21), 2);
        assert_eq!(resum(&w, t21), 2);
        assert_eq!(w.remaining(t21), 0);
    }

    #[test]
    fn next_admissible_at_waits_for_enough_weight_to_leave() {
        // Entries leave in recording order: a cost-2 grant must wait for the
        // second (weight 4) entry only if the first (weight 1) is not enough.
        let w = SlidingWindow::new(5, W);
        let t0 = Instant::now();
        let t1 = at(t0, Duration::from_secs(2));
        assert!(w.try_record_weighted(t0, 1));
        assert!(w.try_record_weighted(t1, 4));
        let now = at(t0, Duration::from_secs(3)); // window full: 1 + 4 = 5
                                                  // Cost 1: the first entry alone frees it — the first entry's edge.
        assert_eq!(w.next_admissible_at(now, 1), Some(at(t0, W)));
        // Cost 2: the first entry (weight 1) is not enough; the second must
        // leave too — the second entry's edge.
        assert_eq!(w.next_admissible_at(now, 2), Some(at(t1, W)));
        // Cost 5: everything must leave — the second entry's edge.
        assert_eq!(w.next_admissible_at(now, 5), Some(at(t1, W)));
        // After the first entry leaves the budget fits cost 1 immediately.
        let slid = at(t0, W);
        assert_eq!(w.next_admissible_at(slid, 1), None);
        assert_eq!(w.next_admissible_at(slid, 2), Some(at(t1, W)));
    }
}
