//! Consumer-path integration tests: the crate must be usable from outside
//! through its public API alone.
//!
//! Every item used here is imported from the crate root — nothing under
//! `src/` is reached into, and no test-only hook exists. The same flow is
//! shipped as a runnable program in `examples/consumer_flow.rs`.
//!
//! Thread usage stays within this unit's ceiling of 8 bounded threads: every
//! spawn goes through `common::spawn_bounded`, and the worker fan-out is
//! `min(thread_budget(), THREAD_CEILING)`.
//!
//! Tests that must let real time pass (TTL deadlines, acquisition timeouts)
//! say so inline, per the ODD testing policy.

mod common;

use jai_inference_rate_limiter_adapter::{AcquireError, Config, ConfigError, RateLimiter};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

/// Maximum worker threads this unit's tests may spawn.
const THREAD_CEILING: usize = 8;

// ── The documented consumer flow ──

#[test]
fn public_api_supports_the_documented_consumer_flow() {
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_millis(120))
        .max_requests_per_minute(4)
        .rate_window(Duration::from_secs(1))
        .try_build()
        .expect("the documented configuration is valid");
    let rl = RateLimiter::new(config);

    let s = rl.stats();
    assert_eq!((s.active, s.available, s.waiting), (0, 2, 0));
    assert_eq!((s.rpm_used, s.rpm_limit), (Some(0), Some(4)));

    // Real clock: the TTL deadline is measured against Instant.
    let lease = rl.acquire().expect("capacity is free");
    std::thread::sleep(Duration::from_millis(200));

    // Renewal is the supported way a long request keeps its capacity.
    lease.extend(Duration::from_millis(400));
    assert_eq!(rl.reclaim(), 0, "an extended lease is not reclaimed");
    assert_eq!(
        rl.stats().available,
        1,
        "the extended lease still holds its capacity"
    );

    drop(lease);
    assert_eq!(rl.stats().active, 0);
    assert_eq!(rl.stats().available, 2);
}

#[test]
fn try_build_reports_validation_errors_instead_of_panicking() {
    let cases = [
        Config::builder().max_concurrent(0).try_build(),
        Config::builder().slot_ttl(Duration::ZERO).try_build(),
        Config::builder().rate_window(Duration::ZERO).try_build(),
        Config::builder()
            .max_requests_per_minute(usize::MAX)
            .try_build(),
    ];
    let expected = [
        ConfigError::ZeroMaxConcurrent,
        ConfigError::ZeroSlotTtl,
        ConfigError::ZeroRateWindow,
    ];

    for (result, want) in cases.iter().take(3).zip(expected) {
        match result {
            Ok(_) => panic!("degenerate configuration was accepted: {want:?}"),
            Err(err) => {
                assert_eq!(*err, want);
                assert!(
                    !err.to_string().is_empty(),
                    "ConfigError must explain itself to a caller"
                );
            }
        }
    }
    match cases.last() {
        Some(Err(ConfigError::MaxRequestsPerMinuteTooLarge { .. })) => {}
        other => panic!("absurd RPM limit must be rejected, got {other:?}"),
    }
}

#[test]
fn try_build_rejects_a_zero_rpm_limit() {
    // A zero limit can never admit a grant: the window never fills, so
    // `next_free_at` is always `None` and every acquisition would be refused.
    // A configuration that can never serve a request must not build.
    let err = Config::builder()
        .max_requests_per_minute(0)
        .try_build()
        .expect_err("max_requests_per_minute(0) would refuse every acquisition");
    assert_eq!(
        err,
        ConfigError::ZeroMaxRequestsPerMinute,
        "a zero RPM limit needs its own variant, not the absurd-allocation one"
    );

    let message = err.to_string();
    assert!(
        message.contains("max_requests_per_minute"),
        "the message must name the rejected field: {message}"
    );
    assert!(
        message.contains("never admit a grant") && message.contains("refused"),
        "the message must say why zero is invalid: {message}"
    );

    // `None` still means "no rate limit": only `Some(0)` is invalid.
    let unlimited = Config::builder()
        .try_build()
        .expect("an unset RPM limit is valid");
    assert_eq!(unlimited.max_requests_per_minute, None);
    let rl = RateLimiter::new(unlimited);
    let lease = rl.try_acquire().expect("an unset limit admits a request");
    let s = rl.stats();
    assert_eq!(
        (s.rpm_limit, s.rpm_used),
        (None, None),
        "no rate limit means no RPM accounting"
    );
    drop(lease);

    // A positive limit is still accepted unchanged.
    assert_eq!(
        Config::builder()
            .max_requests_per_minute(1)
            .try_build()
            .expect("a limit of one is valid")
            .max_requests_per_minute,
        Some(1)
    );
}

// ── Observable effects over the public path ──

#[test]
fn bounded_acquisition_returns_acquire_timeout_instead_of_hanging() {
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(2)
        .try_build()
        .expect("valid configuration");
    let rl = RateLimiter::new(config);
    let held = rl.acquire().expect("capacity is free");

    // Real clock: the timeout is measured against Instant.
    let started = Instant::now();
    let result = rl.try_acquire_for(Duration::from_millis(100));
    let elapsed = started.elapsed();

    assert!(matches!(result, Err(AcquireError::TimedOut(_))));
    assert!(
        elapsed >= Duration::from_millis(100),
        "the bounded acquire must wait for its whole timeout, gave up after {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the bounded acquire must not hang, waited {elapsed:?}"
    );

    // A refused acquisition consumes no rate token and holds no capacity.
    let s = rl.stats();
    assert_eq!(s.active, 1, "only the holder's lease is active");
    assert_eq!(s.rpm_used, Some(1), "the timed-out acquire spent no token");
    assert_eq!(s.waiting, 0, "the refused ticket is retired");

    drop(held);
    let lease = rl
        .try_acquire_for(Duration::from_secs(1))
        .expect("released capacity is granted");
    assert_eq!(
        rl.stats().rpm_used,
        Some(2),
        "an admitted acquire spends one"
    );
    drop(lease);
}

#[test]
fn stats_reflects_active_and_available_counts() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(3)
            .slot_ttl(Duration::from_secs(30))
            .try_build()
            .expect("valid configuration"),
    );

    let mut leases = Vec::new();
    for held in 1..=3 {
        leases.push(rl.acquire().expect("capacity available"));
        let s = rl.stats();
        assert_eq!(s.active, held, "active tracks the held leases");
        assert_eq!(s.available, 3 - held, "available is the remaining capacity");
    }
    assert_eq!(rl.stats().available, 0);

    leases.pop();
    let s = rl.stats();
    assert_eq!((s.active, s.available), (2, 1));
    drop(leases);
    let s = rl.stats();
    assert_eq!((s.active, s.available, s.waiting), (0, 3, 0));
    assert_eq!(s.rpm_limit, None, "RPM limiting is off when unconfigured");
}

#[test]
fn leases_never_exceed_configured_capacity() {
    const CAPACITY: usize = 2;
    const ROUNDS: usize = 4;
    // Worker count scales down under a lowered thread budget instead of
    // failing the guard; the ceiling keeps this unit at or below 8 threads.
    let workers = common::thread_budget().min(THREAD_CEILING);

    let rl = Arc::new(RateLimiter::new(
        Config::builder()
            .max_concurrent(CAPACITY)
            .slot_ttl(Duration::from_secs(30))
            .try_build()
            .expect("valid configuration"),
    ));
    let barrier = Arc::new(Barrier::new(workers));
    let gauge = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let violations = Arc::new(AtomicUsize::new(0));
    let grants = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..workers)
        .map(|_| {
            let rl = Arc::clone(&rl);
            let barrier = Arc::clone(&barrier);
            let gauge = Arc::clone(&gauge);
            let peak = Arc::clone(&peak);
            let violations = Arc::clone(&violations);
            let grants = Arc::clone(&grants);
            common::spawn_bounded(move || {
                barrier.wait();
                for _ in 0..ROUNDS {
                    let slot = rl.acquire().expect("acquire in the public flow");
                    let current = gauge.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    if current > CAPACITY {
                        violations.fetch_add(1, Ordering::SeqCst);
                    }
                    grants.fetch_add(1, Ordering::SeqCst);
                    gauge.fetch_sub(1, Ordering::SeqCst);
                    drop(slot);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("worker thread");
    }

    assert_eq!(
        violations.load(Ordering::SeqCst),
        0,
        "the gauge never observed more than {CAPACITY} concurrent leases"
    );
    assert!(
        peak.load(Ordering::SeqCst) <= CAPACITY,
        "peak concurrency {} exceeded the configured capacity {CAPACITY}",
        peak.load(Ordering::SeqCst)
    );
    assert!(
        peak.load(Ordering::SeqCst) > 0,
        "the gauge must actually observe load"
    );
    assert_eq!(
        grants.load(Ordering::SeqCst),
        workers * ROUNDS,
        "every worker's acquisitions succeed"
    );
    let s = rl.stats();
    assert_eq!(s.active, 0, "all leases were released");
    assert_eq!(s.available, CAPACITY, "all capacity is back");
}
