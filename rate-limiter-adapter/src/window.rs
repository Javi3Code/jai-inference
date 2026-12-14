//! Exact sliding-window rate limiter (requests per window).
//!
//! Keeps a `VecDeque` of grant timestamps; a timestamp leaves the window
//! `window` after it was recorded. Memory is bounded by `limit` entries.
//! Zero dependencies, one short mutex critical section per call.
//!
//! # Fairness
//!
//! The window itself admits whichever caller reaches it first; it keeps no
//! queue of its own. Ordering lives in the pool: its strict FIFO ticket
//! queue decides which waiter may reach the window (see the crate docs), so
//! a fair waiter blocked only by the rate budget holds the head position and
//! the window's finite slide edge (`next_free_at`) guarantees it wakes and
//! admits — the composition cannot deadlock.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Shared sliding window counter.
pub(crate) struct SlidingWindow {
    timestamps: Mutex<VecDeque<Instant>>,
    limit: usize,
    window: Duration,
}

impl SlidingWindow {
    /// Create a window admitting at most `limit` grants per `window`.
    ///
    /// `limit` must be at least 1: a zero limit is permanently full
    /// (`try_record` always refuses and `next_free_at` is always `None`), so
    /// a pool configured with one could never admit a request. The crate's
    /// `validate` rejects `Some(0)` before any window is built.
    pub(crate) fn new(limit: usize, window: Duration) -> Self {
        Self {
            timestamps: Mutex::new(VecDeque::with_capacity(limit)),
            limit,
            window,
        }
    }

    /// Acquire the timestamps lock, recovering the guard even if the mutex
    /// was poisoned: one panic while locked must not brick every later call.
    fn lock(timestamps: &Mutex<VecDeque<Instant>>) -> MutexGuard<'_, VecDeque<Instant>> {
        timestamps.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drop timestamps that have left the window. Caller holds the lock.
    fn prune_locked(timestamps: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while let Some(&front) = timestamps.front() {
            if now.saturating_duration_since(front) >= window {
                timestamps.pop_front();
            } else {
                break;
            }
        }
    }

    /// Try to record a request at `now`. Returns false when the window is full.
    pub(crate) fn try_record(&self, now: Instant) -> bool {
        let mut timestamps = Self::lock(&self.timestamps);
        Self::prune_locked(&mut timestamps, now, self.window);
        if timestamps.len() >= self.limit {
            return false;
        }
        timestamps.push_back(now);
        true
    }

    /// Earliest instant at which a new request could be recorded, or `None`
    /// when a request is admissible right now.
    ///
    /// Returns `None` also in the pathological case where `front + window`
    /// overflows `Instant` (an absurd window length); no such window elapses
    /// in practice.
    pub(crate) fn next_free_at(&self, now: Instant) -> Option<Instant> {
        let mut timestamps = Self::lock(&self.timestamps);
        Self::prune_locked(&mut timestamps, now, self.window);
        timestamps
            .front()
            .and_then(|&front| front.checked_add(self.window))
    }

    /// Number of further grants admissible at `now` (prunes first).
    /// Used by the pool's wake accounting: a release or reclaim may wake at
    /// most this many waiters when a rate budget also gates admission.
    pub(crate) fn remaining(&self, now: Instant) -> usize {
        let mut timestamps = Self::lock(&self.timestamps);
        Self::prune_locked(&mut timestamps, now, self.window);
        self.limit.saturating_sub(timestamps.len())
    }

    /// Number of grants currently inside the window at `now` (prunes first).
    /// Used by the stats snapshot.
    pub(crate) fn used(&self, now: Instant) -> usize {
        let mut timestamps = Self::lock(&self.timestamps);
        Self::prune_locked(&mut timestamps, now, self.window);
        timestamps.len()
    }

    /// The configured admission limit.
    pub(crate) fn limit(&self) -> usize {
        self.limit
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
        assert!(w.try_record(t0));
        let edge = at(t0, W);
        assert!(
            w.try_record(edge),
            "grant exactly at front+window is admitted"
        );
        assert_eq!(w.used(edge), 1);
    }

    #[test]
    fn grant_one_nanosecond_before_window_edge_is_rate_limited() {
        let w = SlidingWindow::new(1, W);
        let t0 = Instant::now();
        assert!(w.try_record(t0));
        let almost = at(t0, W - Duration::from_nanos(1));
        assert!(
            !w.try_record(almost),
            "one nanosecond before the edge the timestamp is still in the window"
        );
        assert_eq!(w.used(almost), 1);
        // One nanosecond later the same grant is admitted.
        assert!(w.try_record(at(t0, W)));
    }

    #[test]
    fn window_exhaustion_blocks_until_prune() {
        let w = SlidingWindow::new(2, W);
        let t0 = Instant::now();
        assert!(w.try_record(t0));
        assert!(w.try_record(at(t0, Duration::from_secs(5))));
        let full = at(t0, Duration::from_secs(6));
        assert!(
            !w.try_record(full),
            "third grant in a full window is refused"
        );
        // The next free instant is exactly front + window of the oldest grant.
        assert_eq!(w.next_free_at(full), Some(at(t0, W)));
        assert!(!w.try_record(at(t0, W - Duration::from_nanos(1))));
        assert!(w.try_record(at(t0, W)), "window admits again at the edge");
    }

    #[test]
    fn prune_removes_only_timestamps_that_left_the_window() {
        let w = SlidingWindow::new(3, W);
        let t0 = Instant::now();
        let t1 = at(t0, Duration::from_secs(3));
        assert!(w.try_record(t0));
        assert!(w.try_record(t1));

        // At t0+12s: t0 left (12s >= 10s), t1 is still inside (9s < 10s).
        assert_eq!(w.used(at(t0, Duration::from_secs(12))), 1);
        // At t0+13s: t1 left too (10s >= 10s); nothing is in the window.
        let now = at(t0, Duration::from_secs(13));
        assert_eq!(w.used(now), 0);
        assert_eq!(w.next_free_at(now), None, "empty window admits immediately");
    }

    #[test]
    fn limit_accessor_reports_the_configured_bound() {
        let w = SlidingWindow::new(7, W);
        assert_eq!(w.limit(), 7);
    }
}
