//! Injectable monotonic clock (S4 audit hardening, T2): the core's single
//! time source, so every timing decision — lease TTL deadlines, the RPM
//! window's prune and slide edges, the keyed table's idle clock, the
//! waiter-queue ages — is testable without real-clock sleeps.
//!
//! The abstraction mirrors the Go bucket's `NewWithClock`
//! (`providers/nan/internal/ratelimit/bucket.go`): the default constructor
//! wires [`SystemClock`] (`Instant::now`, byte-identical to the pre-clock
//! behaviour), and a test can wire a manually advanced [`FakeClock`]
//! instead. The public API is additive — [`crate::RateLimiter::new`] and
//! [`crate::KeyedRateLimiter::try_new`] keep their signatures and the
//! system clock — and the clock is injected through the constructors
//! ([`crate::RateLimiter::new_with_clock`],
//! [`crate::KeyedRateLimiter::try_new_with_clock`]), never through
//! [`crate::Config`].
//!
//! # What the clock does NOT drive
//!
//! The blocking acquire paths park on `std::sync::Condvar`, whose wait is
//! real time: a parked waiter wakes on a targeted signal (release, reclaim,
//! admission, retirement) or on its bounded park expiry — the *duration* of
//! which is computed from the clock — but never on a clock advance. A fake
//! clock therefore makes the timing *decisions* deterministic (deadlines,
//! slide edges, prune instants, ages) without making a parked thread wake
//! on demand; the blocking-path tests stay on the real clock.

use std::fmt::Debug;
use std::time::Instant;

/// A monotonic time source: the core reads every timing decision through
/// this trait, so a test can substitute a manually advanced clock for the
/// system one.
///
/// Implementations must be monotonic (never go backwards) and cheap to
/// call — the acquire paths read it once per call, under the locks they
/// already hold. `Debug + Send + Sync` so a clock can live inside the
/// pool's shared state.
pub trait MonoClock: Debug + Send + Sync {
    /// The current monotonic instant.
    fn now(&self) -> Instant;
}

/// The default clock: the system monotonic clock, `Instant::now`.
///
/// Byte-identical to the pre-clock behaviour: every default-constructed
/// limiter ([`crate::RateLimiter::new`],
/// [`crate::KeyedRateLimiter::try_new`]) reads its time through this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemClock;

impl MonoClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Test-only clock helpers (S4 audit hardening, T2).
///
/// [`FakeClock`] is a manually advanced monotonic clock: it starts at an
/// arbitrary base instant (only differences matter — every timing decision
/// in the core is a duration against `now`) and moves forward exactly by
/// the advances the test applies. Window slides, TTL reclamation and keyed
/// idle eviction become deterministic, sleep-free assertions.
pub mod test_clock {
    use super::MonoClock;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    /// The fake clock's mutable state: the base instant plus the total
    /// advanced so far.
    #[derive(Debug)]
    struct ClockState {
        base: Instant,
        offset: Duration,
    }

    /// A manually advanced monotonic clock for tests.
    ///
    /// `now()` is always `base + offset`; [`FakeClock::advance`] moves the
    /// offset forward (never backwards — the core's timing decisions assume
    /// monotonicity). Cheap and `Send + Sync`, so it can be shared with
    /// the limiter under test and advanced from another thread.
    ///
    /// ```
    /// use jai_inference_rate_limiter_adapter::test_clock::FakeClock;
    /// use std::time::Duration;
    ///
    /// let clock = FakeClock::new();
    /// let t0 = clock.now();
    /// clock.advance(Duration::from_millis(150));
    /// assert_eq!(clock.now().saturating_duration_since(t0), Duration::from_millis(150));
    /// ```
    #[derive(Debug)]
    pub struct FakeClock {
        state: Mutex<ClockState>,
    }

    impl FakeClock {
        /// A fake clock at an arbitrary base instant with zero offset.
        pub fn new() -> Self {
            Self {
                state: Mutex::new(ClockState {
                    base: Instant::now(),
                    offset: Duration::ZERO,
                }),
            }
        }

        /// Move the clock forward by `delta`. Monotonic: the offset never
        /// decreases. A `delta` that would overflow the base instant is
        /// clamped to the horizon (the same rule as the pool's lease
        /// deadlines) instead of panicking.
        pub fn advance(&self, delta: Duration) {
            let mut state = Self::lock(&self.state);
            state.offset = state
                .offset
                .checked_add(delta)
                .unwrap_or(Duration::from_secs(86_400 * 365));
        }

        /// The current fake instant (`base + offset`), for assertions that
        /// compare against the clock's own view of time.
        pub fn now(&self) -> Instant {
            let state = Self::lock(&self.state);
            state.base.checked_add(state.offset).unwrap_or(state.base)
        }

        /// Lock the state, tolerating poisoning like every other lock in
        /// this crate: one panic while locked must not brick the clock.
        fn lock(state: &Mutex<ClockState>) -> MutexGuard<'_, ClockState> {
            state.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl Default for FakeClock {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MonoClock for FakeClock {
        fn now(&self) -> Instant {
            Self::now(self)
        }
    }
}
