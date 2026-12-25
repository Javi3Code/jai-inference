//! S4 audit hardening (T2): the injectable monotonic clock.
//!
//! The core reads every timing decision through a [`MonoClock`]: the pool
//! lock paths, the RPM window and the keyed table's idle clock. The default
//! is [`SystemClock`] (`Instant::now`, byte-identical to the pre-clock
//! behaviour); [`FakeClock`] is a manually advanced monotonic clock so the
//! timing behavior — window slides, TTL reclamation, keyed idle eviction —
//! is testable deterministically, without real-clock sleeps.
//!
//! The blocking acquire paths park on `std::sync::Condvar`, whose wait is
//! real time and cannot be driven by a fake clock (a parked waiter wakes on
//! a signal or on its bounded real-time park expiry, never on a clock
//! advance), so those tests stay on the real clock — see the kept smoke
//! tests in `rpm_tests.rs` and `weighted_cost_tests.rs`.

use jai_inference_rate_limiter_adapter::test_clock::FakeClock;
use jai_inference_rate_limiter_adapter::{Config, KeyedOptions, KeyedRateLimiter, RateLimiter};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

fn cost(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("test costs are non-zero")
}

// ── The RPM window slides on clock advances, not on sleeps ──

#[test]
fn fake_clock_window_slides_without_sleeping() {
    let clock = Arc::new(FakeClock::new());
    let rl = RateLimiter::new_with_clock(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(Duration::from_secs(30))
            .max_requests_per_minute(2)
            .rate_window(Duration::from_millis(150))
            .build(),
        clock.clone(),
    );

    let a = rl.try_acquire().expect("request 1");
    drop(a);
    let b = rl.try_acquire().expect("request 2");
    drop(b);
    assert!(rl.try_acquire().is_none(), "window full");

    // One clock advance — no sleep — slides the window past both grants.
    clock.advance(Duration::from_millis(150));
    assert!(
        rl.try_acquire().is_some(),
        "old timestamps must leave the window"
    );
}

#[test]
fn fake_clock_window_edge_is_exact() {
    // The prune compares `now - front >= window`: one nanosecond before the
    // edge the grant is still inside, exactly at the edge it leaves. The
    // fake clock pins both sides of the edge deterministically.
    let clock = Arc::new(FakeClock::new());
    let rl = RateLimiter::new_with_clock(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_secs(30))
            .max_requests_per_minute(1)
            .rate_window(Duration::from_millis(100))
            .build(),
        clock.clone(),
    );

    let grant = rl.try_acquire().expect("the first grant");
    drop(grant);

    clock.advance(Duration::from_millis(99));
    assert!(
        rl.try_acquire().is_none(),
        "one millisecond before the edge the grant is still inside the window"
    );

    clock.advance(Duration::from_millis(1));
    assert!(
        rl.try_acquire().is_some(),
        "exactly at the edge the grant leaves the window"
    );
}

#[test]
fn fake_clock_weighted_costs_slide_deterministically() {
    // Limit 5, window 200 ms: cost 3 at t0 and cost 2 at t0+150 ms fill the
    // window. At t0+200 ms the cost-3 grant leaves (budget 2); at t0+350 ms
    // the cost-2 grant leaves too. Every step is a clock advance, no sleep.
    let clock = Arc::new(FakeClock::new());
    let rl = RateLimiter::new_with_clock(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(Duration::from_secs(30))
            .max_requests_per_minute(5)
            .rate_window(Duration::from_millis(200))
            .build(),
        clock.clone(),
    );

    let x = rl.try_acquire_cost(cost(3)).expect("cost 3");
    clock.advance(Duration::from_millis(150));
    let y = rl
        .try_acquire_cost(cost(2))
        .expect("cost 2 fills the window");
    drop(x);
    drop(y);
    assert!(rl.try_acquire_cost(cost(1)).is_none(), "the window is full");

    // First edge: the cost-3 grant leaves — budget 2, cost 1 fits.
    clock.advance(Duration::from_millis(50));
    assert!(
        rl.try_acquire_cost(cost(1)).is_some(),
        "the first slide edge frees one unit"
    );

    // Second edge: the cost-2 grant left at t0+350 ms and the cost-1 grant
    // leaves at t0+400 ms — everything is out, the full budget is back.
    clock.advance(Duration::from_millis(200));
    assert!(
        rl.try_acquire_cost(cost(5)).is_some(),
        "the window is empty"
    );
}

// ── Lease TTL reclamation is deterministic on the fake clock ──

#[test]
fn fake_clock_ttl_reclaim_is_deterministic() {
    let clock = Arc::new(FakeClock::new());
    let rl = RateLimiter::new_with_clock(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_millis(100))
            .build(),
        clock.clone(),
    );

    let zombie = rl.acquire().expect("acquire");
    clock.advance(Duration::from_millis(99));
    assert_eq!(
        rl.reclaim(),
        0,
        "one millisecond before the TTL: not a zombie"
    );
    assert_eq!(rl.count_expired(), 0);

    clock.advance(Duration::from_millis(1));
    assert_eq!(rl.reclaim(), 1, "exactly at the TTL the lease is a zombie");
    assert_eq!(rl.count_expired(), 0, "the reclaim drained the heap");

    // The reclaimed capacity is reusable, and the late drop is a no-op.
    let fresh = rl.try_acquire().expect("the reclaimed id is reused");
    drop(zombie);
    assert!(
        rl.try_acquire().is_none(),
        "the late drop did not free the fresh lease"
    );
    drop(fresh);
}

#[test]
fn fake_clock_extend_renews_the_lease_deterministically() {
    let clock = Arc::new(FakeClock::new());
    let rl = RateLimiter::new_with_clock(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_millis(100))
            .build(),
        clock.clone(),
    );

    let slot = rl.acquire().expect("acquire");
    clock.advance(Duration::from_millis(150)); // past the original TTL
    slot.extend(Duration::from_millis(400)); // renewed while still in flight
    clock.advance(Duration::from_millis(120)); // past the original deadline
    assert_eq!(rl.reclaim(), 0, "an extended lease must not be reclaimed");
    assert!(
        rl.try_acquire().is_none(),
        "the extended lease keeps its capacity"
    );

    clock.advance(Duration::from_millis(400)); // past the extended deadline
    assert_eq!(
        rl.reclaim(),
        1,
        "reclaimed once the extended deadline passes"
    );
}

// ── The keyed table's idle clock is deterministic too ──

#[test]
fn fake_clock_keyed_idle_eviction_is_deterministic() {
    let clock = Arc::new(FakeClock::new());
    let keyed = KeyedRateLimiter::try_new_with_clock(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(Duration::from_secs(30))
            .build(),
        KeyedOptions {
            max_keys: 4,
            idle_ttl: Duration::from_millis(100),
        },
        clock.clone(),
    )
    .expect("valid keyed options");

    let slot = keyed.acquire("tenant-42").expect("acquire");
    drop(slot);

    // Touched at t0: not idle yet.
    assert_eq!(keyed.evict_idle(), 0, "a freshly touched key is not idle");
    assert!(keyed.stats("tenant-42").is_some());

    clock.advance(Duration::from_millis(100));
    assert_eq!(keyed.evict_idle(), 1, "exactly at idle_ttl the key is idle");
    assert!(
        keyed.stats("tenant-42").is_none(),
        "an evicted key's budget does not survive"
    );
    assert_eq!(keyed.len(), 0);

    // A later access starts from a fresh limiter.
    let fresh = keyed.try_acquire("tenant-42").expect("fresh access");
    assert_eq!(keyed.len(), 1);
    drop(fresh);
}

// ── The default construction keeps the real clock (smoke) ──

#[test]
fn default_construction_uses_the_system_clock() {
    // Real clock smoke: `RateLimiter::new` (no clock injected) keeps the
    // pre-clock behaviour — the window slides on real time.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(Duration::from_secs(30))
            .max_requests_per_minute(1)
            .rate_window(Duration::from_millis(100))
            .build(),
    );

    let grant = rl.try_acquire().expect("the first grant");
    drop(grant);
    assert!(rl.try_acquire().is_none(), "window full on the real clock");

    std::thread::sleep(Duration::from_millis(150));
    assert!(
        rl.try_acquire().is_some(),
        "the real clock slides the window"
    );
}
