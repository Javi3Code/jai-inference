//! S4 audit hardening: poisoned-lock recovery.
//!
//! Every interior mutex of this crate — the pool lock (`src/semaphore.rs`),
//! the RPM window lock (`src/window.rs`) and the keyed table's shard locks
//! (`src/keyed.rs`) — is acquired through a `PoisonError::into_inner`
//! tolerance: one panic while locked must not brick every later call. This
//! file pins that tolerance at the behavior level: each test poisons exactly
//! one of those mutexes (through the `#[doc(hidden)]` test hooks in
//! `jai_inference_rate_limiter_adapter::test_support`, which panic while
//! holding the target lock) and then asserts that the limiter recovers
//! through the public API with consistent state afterwards — counters,
//! waiters and window sums intact.
//!
//! The poison hooks are test-only: they are `#[doc(hidden)]`, panic by
//! design, and exist so these integration tests can reach the crate's
//! interior mutexes, which are private by construction.

mod common;

use jai_inference_rate_limiter_adapter::test_support::{
    poison_keyed_shard_lock, poison_pool_lock, poison_window_lock,
};
use jai_inference_rate_limiter_adapter::{Config, KeyedOptions, KeyedRateLimiter, RateLimiter};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

/// Run the poison hook, expecting it to panic: the panic while holding the
/// lock IS the poisoning mechanism, not a test failure.
fn poison(f: impl FnOnce()) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    assert!(
        result.is_err(),
        "the poison hook must panic while holding the lock"
    );
}

fn config() -> Config {
    Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(4)
        .rate_window(Duration::from_secs(60))
        .build()
}

// ── Semaphore path: the pool lock (src/semaphore.rs, Pool::lock_state) ──

#[test]
fn poisoned_pool_lock_recovers_with_consistent_counters() {
    let rl = RateLimiter::new(config());

    // State before the poison: one live lease and one recorded grant.
    let held = rl.acquire().expect("acquire before poison");
    let before = rl.stats();
    assert_eq!((before.active, before.rpm_used), (1, Some(1)));

    poison(|| poison_pool_lock(&rl));

    // Recovery through the public API: every lock-taking call recovers via
    // PoisonError::into_inner — reads, acquire, release, reclaim, extend.
    let s = rl.stats();
    assert_eq!(s.active, 1, "the live lease survives the poison");
    assert_eq!(s.rpm_used, Some(1), "the window sum survives the poison");

    held.extend(Duration::from_secs(5)); // takes the pool lock
    assert_eq!(rl.reclaim(), 0, "the live lease is not a zombie");

    let second = rl.try_acquire().expect("capacity 2 admits a second slot");
    assert_eq!(rl.stats().active, 2);
    assert_eq!(rl.stats().rpm_used, Some(2));
    drop(second);

    let third = rl.acquire().expect("blocking acquire recovers too");
    assert_eq!(rl.stats().active, 2);
    drop(third);
    drop(held);

    // Final consistency: every counter exact, nothing leaked. Three grants
    // were recorded (held, second, third) and all inside the 60 s window.
    let s = rl.stats();
    assert_eq!(s.active, 0);
    assert_eq!(s.available, 2);
    assert_eq!(s.waiting, 0, "no waiter leaked");
    assert_eq!(s.rpm_used, Some(3), "the window sum is exact");
    assert_eq!(s.rpm_remaining, Some(1));
    assert_eq!(s.admitted_total, 3, "held + second + third");
    assert_eq!(s.expired_total, 0);
}

#[test]
fn poisoned_pool_lock_recovers_a_parked_waiter() {
    let rl = std::sync::Arc::new(RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_secs(30))
            .build(),
    ));
    let holder = rl.acquire().expect("hold the only slot");

    let rl_waiter = std::sync::Arc::clone(&rl);
    let waiter = common::spawn_bounded(move || {
        // Real clock: the waiter parks until the holder releases.
        let slot = rl_waiter.acquire().expect("admits after the release");
        drop(slot);
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while rl.stats().waiting == 0 {
        assert!(
            Instant::now() < deadline,
            "the waiter never parked (waiting={})",
            rl.stats().waiting
        );
        std::thread::yield_now();
    }

    // Poison the pool lock while a waiter is parked on its own condvar.
    poison(|| poison_pool_lock(&rl));

    // The release recovers the poisoned lock, signals the parked waiter,
    // and the waiter admits — the queue and the waiting counter stay exact.
    drop(holder);
    waiter.join().expect("waiter thread");

    let s = rl.stats();
    assert_eq!(s.waiting, 0, "the parked waiter retired exactly once");
    assert_eq!(s.active, 0);
    assert_eq!(s.admitted_total, 2, "holder plus waiter");
}

// ── Window path: the RPM window lock (src/window.rs, SlidingWindow::lock) ──

#[test]
fn poisoned_window_lock_recovers_with_consistent_window_sum() {
    // Short window so the real-clock slide below is quick (named per the
    // ODD testing policy): the refusal and the fresh grant both go through
    // the recovered window lock.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(Duration::from_secs(30))
            .max_requests_per_minute(4)
            .rate_window(Duration::from_millis(100))
            .build(),
    );

    // Two grants of different weights fill the window before the poison.
    let a = rl
        .try_acquire_cost(NonZeroU32::new(3).expect("3"))
        .expect("cost 3");
    let b = rl
        .try_acquire_cost(NonZeroU32::new(1).expect("1"))
        .expect("cost 1");
    assert_eq!(rl.stats().rpm_used, Some(4), "the window is full (4/4)");

    // The window hook holds the pool lock while poisoning the window lock,
    // so both interior mutexes are poisoned; the window tolerance is the
    // one under test (the pool tolerance is pinned separately above).
    poison(|| poison_window_lock(&rl));

    // Recovery on the refusal path: the window lock recovers via into_inner,
    // the full window still refuses, and the refusal spends nothing.
    assert!(
        rl.try_acquire_cost(NonZeroU32::new(1).expect("1"))
            .is_none(),
        "the full window still refuses after the poison"
    );
    assert_eq!(
        rl.stats().rpm_used,
        Some(4),
        "the refusal changed nothing after the poison"
    );

    // Real clock: let the window slide past both grants, then record a
    // fresh grant through the recovered window lock — the running sum keeps
    // its grant-add invariant.
    std::thread::sleep(Duration::from_millis(150));
    let c = rl
        .try_acquire_cost(NonZeroU32::new(2).expect("2"))
        .expect("the slid window admits cost 2 after the poison");
    assert_eq!(rl.stats().rpm_used, Some(2), "the fresh grant is recorded");
    assert_eq!(rl.stats().rpm_remaining, Some(2));
    drop(c);
    drop(a);
    drop(b);
    assert_eq!(rl.stats().active, 0, "the leases released exactly");
}

// ── Keyed path: the shard locks (src/keyed.rs, lock_shard) ──

#[test]
fn poisoned_keyed_shard_lock_recovers_with_consistent_table_state() {
    let keyed = KeyedRateLimiter::try_new(
        config(),
        KeyedOptions {
            max_keys: 4,
            idle_ttl: Duration::from_secs(300),
        },
    )
    .expect("valid keyed options");

    // Populate the table: one key with a live lease and a recorded grant.
    let held = keyed.acquire("tenant-42").expect("acquire for tenant-42");
    assert_eq!(keyed.len(), 1);
    let before = keyed.stats("tenant-42").expect("stats for tenant-42");
    assert_eq!((before.active, before.rpm_used), (1, Some(1)));

    // Poison the shard mutex that owns "tenant-42".
    poison(|| poison_keyed_shard_lock(&keyed, "tenant-42"));

    // Recovery through the public API: every shard-lock path recovers via
    // into_inner — reads, acquire, stats, eviction.
    assert_eq!(keyed.len(), 1, "the table size survives the poison");
    let s = keyed.stats("tenant-42").expect("stats recover");
    assert_eq!(s.active, 1, "the key's lease survives the poison");
    assert_eq!(s.rpm_used, Some(1), "the key's window sum survives");

    // A second acquire for the same key touches the shard (restarting its
    // idle clock) and admits from the key's own pool.
    let second = keyed.try_acquire("tenant-42").expect("second slot");
    assert_eq!(keyed.stats("tenant-42").expect("stats").active, 2);
    drop(second);

    // Eviction sweeps through the shard lock too: the live key is kept.
    assert_eq!(keyed.evict_idle(), 0, "a live key is never evicted");
    drop(held);

    // Final consistency: the table and the key's counters are exact. Two
    // grants were recorded (held + second), both inside the 60 s window.
    assert_eq!(keyed.len(), 1);
    let s = keyed.stats("tenant-42").expect("stats after release");
    assert_eq!(s.active, 0);
    assert_eq!(s.rpm_used, Some(2), "the window sum is exact");
    assert_eq!(s.admitted_total, 2);
}
