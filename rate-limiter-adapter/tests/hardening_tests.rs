//! Hardening tests: lease renewal, bounded acquisition, builder validation,
//! stats snapshots, concurrent RPM accounting and peak concurrency.
//!
//! Most tests here are deterministic. Tests that must let real time pass
//! (TTL zombie paths, renewal, bounded acquisition) are marked with a comment
//! naming the real-clock dependency, per the ODD testing policy.

mod common;

use common::thread_budget;
use jai_inference_rate_limiter_adapter::{AcquireError, Config, ConfigError, RateLimiter};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

// ── Builder validation ──

#[test]
fn try_build_rejects_degenerate_values() {
    assert!(matches!(
        Config::builder().max_concurrent(0).try_build(),
        Err(ConfigError::ZeroMaxConcurrent)
    ));
    assert!(matches!(
        Config::builder().slot_ttl(Duration::ZERO).try_build(),
        Err(ConfigError::ZeroSlotTtl)
    ));
    assert!(matches!(
        Config::builder().rate_window(Duration::ZERO).try_build(),
        Err(ConfigError::ZeroRateWindow)
    ));
    assert!(matches!(
        Config::builder()
            .max_requests_per_minute(usize::MAX)
            .try_build(),
        Err(ConfigError::MaxRequestsPerMinuteTooLarge { .. })
    ));
    // Valid configurations still build.
    assert!(Config::builder().try_build().is_ok());
    assert!(Config::builder()
        .max_requests_per_minute(60)
        .try_build()
        .is_ok());
}

#[test]
#[should_panic(expected = "invalid rate limiter configuration")]
fn build_panics_on_zero_max_concurrent() {
    let _ = Config::builder().max_concurrent(0).build();
}

#[test]
#[should_panic(expected = "invalid rate limiter configuration")]
fn build_panics_on_zero_slot_ttl() {
    let _ = Config::builder().slot_ttl(Duration::ZERO).build();
}

#[test]
#[should_panic(expected = "invalid rate limiter configuration")]
fn build_panics_on_zero_rate_window() {
    let _ = Config::builder().rate_window(Duration::ZERO).build();
}

#[test]
#[should_panic(expected = "invalid rate limiter configuration")]
fn build_panics_on_absurd_max_requests_per_minute() {
    let _ = Config::builder()
        .max_requests_per_minute(usize::MAX)
        .build();
}

// ── Bounded acquisition (try_acquire_for) ──

#[test]
fn try_acquire_for_times_out_without_consuming_rate_budget() {
    // RPM budget fully consumed while capacity is free: a bounded acquire
    // must wait for the budget, give up, and leave the window untouched.
    let config = Config::builder()
        .max_concurrent(4)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(2)
        .build();
    let rl = RateLimiter::new(config);

    let a = rl.acquire().expect("grant 1");
    drop(a);
    let b = rl.acquire().expect("grant 2");
    drop(b);
    assert_eq!(rl.stats().rpm_used, Some(2));

    // Real clock: the timeout is measured against Instant.
    let result = rl.try_acquire_for(Duration::from_millis(50));
    assert!(matches!(result, Err(AcquireError::TimedOut(_))));

    // The timed-out caller consumed no rate token.
    let s = rl.stats();
    assert_eq!(
        s.rpm_used,
        Some(2),
        "timed-out acquire must not record a grant"
    );
    assert_eq!(s.active, 0);
}

#[test]
fn try_acquire_for_succeeds_once_holder_releases() {
    // Real clock: the holder sleeps before releasing; the bounded acquire
    // must park and wake on the release notification.
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_secs(30))
        .build();
    let rl = Arc::new(RateLimiter::new(config));

    let holder_ready = Arc::new(AtomicBool::new(false));
    let ready = Arc::clone(&holder_ready);
    let rl_for_thread = Arc::clone(&rl);
    let holder = common::spawn_bounded(move || {
        let slot = rl_for_thread.acquire().expect("holder acquires");
        ready.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        drop(slot);
    });

    while !holder_ready.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let slot = rl
        .try_acquire_for(Duration::from_secs(5))
        .expect("bounded acquire succeeds after the holder releases");
    drop(slot);
    holder.join().expect("holder thread");
}

// ── Concurrent RPM accounting ──

#[test]
fn concurrent_rpm_grants_are_exact_within_and_after_window() {
    const LIMIT: usize = 5;
    const THREADS_MAX: usize = 12;
    const WINDOW: Duration = Duration::from_secs(2);
    // Worker count scales down under a lowered thread budget instead of
    // failing the guard; the exact-grant assertions are unchanged.
    let threads = thread_budget().min(THREADS_MAX);

    let config = Config::builder()
        .max_concurrent(threads)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(LIMIT)
        .rate_window(WINDOW)
        .build();
    let rl = Arc::new(RateLimiter::new(config));
    let barrier = Arc::new(Barrier::new(threads));
    let granted = Arc::new(AtomicUsize::new(0));

    // Phase 1: within one window, exactly LIMIT grants happen in total.
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let rl = Arc::clone(&rl);
            let barrier = Arc::clone(&barrier);
            let granted = Arc::clone(&granted);
            common::spawn_bounded(move || {
                barrier.wait();
                while let Ok(_slot) = rl.try_acquire_for(Duration::from_millis(20)) {
                    granted.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker");
    }
    assert_eq!(
        granted.load(Ordering::Relaxed),
        LIMIT,
        "exactly {LIMIT} grants in one window, no more"
    );

    // Phase 2: once the window slides past every grant, the full limit is
    // admissible again (real clock: the window must elapse).
    std::thread::sleep(WINDOW + Duration::from_millis(200));
    let mut second_wave = 0usize;
    while let Ok(_slot) = rl.try_acquire_for(Duration::from_millis(50)) {
        second_wave += 1;
    }
    assert_eq!(
        second_wave, LIMIT,
        "the fresh window admits the full limit again"
    );
    assert_eq!(rl.stats().rpm_used, Some(LIMIT));
}

// ── Peak concurrency ──

#[test]
fn peak_concurrency_never_exceeds_max_concurrent() {
    const MAX: usize = 3;
    const THREADS_MAX: usize = 20;
    const ROUNDS: usize = 5;
    // Worker count scales down under a lowered thread budget instead of
    // failing the guard; the peak/violation assertions are unchanged.
    let threads = thread_budget().min(THREADS_MAX);

    let config = Config::builder()
        .max_concurrent(MAX)
        .slot_ttl(Duration::from_secs(30))
        .build();
    let rl = Arc::new(RateLimiter::new(config));
    let barrier = Arc::new(Barrier::new(threads));
    let gauge = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let violations = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let rl = Arc::clone(&rl);
            let barrier = Arc::clone(&barrier);
            let gauge = Arc::clone(&gauge);
            let peak = Arc::clone(&peak);
            let violations = Arc::clone(&violations);
            common::spawn_bounded(move || {
                barrier.wait();
                for _ in 0..ROUNDS {
                    // Other workers are waiting on this acquire right now.
                    let _slot = rl.acquire().expect("acquire");
                    let current = gauge.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    if current > MAX {
                        violations.fetch_add(1, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    gauge.fetch_sub(1, Ordering::SeqCst);
                    drop(_slot);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker");
    }

    assert_eq!(
        violations.load(Ordering::SeqCst),
        0,
        "gauge never exceeds max"
    );
    assert!(peak.load(Ordering::SeqCst) <= MAX);
    assert!(
        peak.load(Ordering::SeqCst) > 0,
        "the gauge must actually observe load"
    );
}

// ── Lease renewal (Slot::extend) ──

#[test]
fn extend_keeps_long_request_alive_then_reclaim_resumes() {
    // Real clock: renewal is measured against the pool's TTL deadlines.
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_millis(80))
        .build();
    let rl = RateLimiter::new(config);

    let slot = rl.acquire().expect("acquire");
    std::thread::sleep(Duration::from_millis(120)); // past the original TTL
    slot.extend(Duration::from_millis(400)); // renewed while still in flight
    std::thread::sleep(Duration::from_millis(120)); // past the original deadline

    assert_eq!(rl.reclaim(), 0, "an extended lease must not be reclaimed");
    assert!(
        rl.try_acquire().is_none(),
        "the extended lease keeps its capacity"
    );

    std::thread::sleep(Duration::from_millis(350)); // past the extended deadline

    assert_eq!(
        rl.reclaim(),
        1,
        "reclaimed once the extended deadline passes"
    );
}

#[test]
fn extend_and_late_drop_on_reused_id_are_noops() {
    // Real clock: the lease must expire and be reclaimed first.
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_millis(60))
        .build();
    let rl = RateLimiter::new(config);

    let stale = rl.acquire().expect("acquire"); // id 0, generation 0
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rl.reclaim(), 1, "the held-past-TTL lease is reclaimed");

    // A new lease reuses the same slot id with a fresh generation.
    let fresh = rl.try_acquire().expect("reclaimed id is reused");
    stale.extend(Duration::from_secs(30)); // generation mismatch: no-op
    assert!(
        rl.try_acquire().is_none(),
        "extend on a stale slot must not resurrect capacity"
    );

    // Late drop of the reclaimed lease must not release the reused id.
    drop(stale);
    assert!(
        rl.try_acquire().is_none(),
        "late drop of a reused id must not release the fresh lease"
    );

    drop(fresh);
    assert!(
        rl.try_acquire().is_some(),
        "the fresh lease drop frees capacity"
    );
}

// ── Stats snapshot ──

#[test]
fn stats_snapshot_reflects_pool_state() {
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(5)
        .build();
    let rl = RateLimiter::new(config);

    let s = rl.stats();
    assert_eq!(s.active, 0);
    assert_eq!(s.available, 2);
    assert_eq!(s.waiting, 0);
    assert_eq!(s.expired_total, 0);
    assert_eq!(s.rpm_used, Some(0));
    assert_eq!(s.rpm_limit, Some(5));

    let a = rl.acquire().expect("acquire");
    let s = rl.stats();
    assert_eq!(s.active, 1);
    assert_eq!(s.available, 1);
    assert_eq!(s.rpm_used, Some(1));
    drop(a);

    // A blocked caller is counted in `waiting`.
    let rl2 = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_secs(30))
            .build(),
    );
    let held = rl2.acquire().expect("hold the only slot");
    let rl2_clone = rl2.clone();
    let waiter = common::spawn_bounded(move || {
        // Real clock: the waiter parks until the holder releases.
        let _ = rl2_clone.try_acquire_for(Duration::from_secs(5));
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while rl2.stats().waiting == 0 {
        assert!(
            Instant::now() < deadline,
            "waiting counter must observe the parked caller"
        );
        std::thread::yield_now();
    }
    drop(held);
    waiter.join().expect("waiter");
}

#[test]
fn stats_expired_total_counts_reclaimed_zombies() {
    // Real clock: the lease must pass its TTL before lazy reclaim.
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_millis(60))
        .build();
    let rl = RateLimiter::new(config);

    let _zombie = rl.acquire().expect("acquire");
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(rl.stats().expired_total, 0, "reclaim has not run yet");
    let _new = rl
        .try_acquire()
        .expect("lazy reclaim frees the zombie's capacity");
    assert_eq!(
        rl.stats().expired_total,
        1,
        "lazy reclaim counts as expired"
    );
    drop(_new);
    drop(_zombie); // late drop of a reclaimed lease: no-op
}

// ── Debug rendering ──

#[test]
fn debug_renders_slot_and_limiter_state() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(Duration::from_secs(30))
            .max_requests_per_minute(5)
            .build(),
    );

    // A live lease renders as in use.
    let slot = rl.acquire().expect("acquire");
    let rendered = format!("{slot:?}");
    assert!(rendered.contains("in_use: true"), "got {rendered}");
    assert!(rendered.contains("id:"), "got {rendered}");
    assert!(rendered.contains("generation:"), "got {rendered}");

    // The limiter renders a live Stats snapshot.
    let rendered = format!("{rl:?}");
    assert!(rendered.contains("active: 1"), "got {rendered}");
    assert!(rendered.contains("rpm_limit: Some(5)"), "got {rendered}");
    drop(slot);

    // A reclaimed (zombie) lease still renders, as no longer in use.
    // Real clock: the lease must pass its TTL before reclaim.
    let rl2 = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_millis(60))
            .build(),
    );
    let zombie = rl2.acquire().expect("acquire");
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(rl2.reclaim(), 1);
    let rendered = format!("{zombie:?}");
    assert!(
        rendered.contains("in_use: false"),
        "a reclaimed lease must render as not in use, got {rendered}"
    );
    drop(zombie); // late drop of a reclaimed lease: no-op
}
