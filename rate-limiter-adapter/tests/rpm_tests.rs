//! Tests para el límite de requests por minuto (sliding window).
//!
//! The window-slide tests use the injectable fake clock (S4/T2) so the
//! timing is deterministic without sleeps; the blocking-acquire test keeps
//! the real clock on purpose — a parked waiter wakes on a signal or on its
//! bounded real-time park expiry, never on a clock advance, so that path
//! cannot be driven by a fake clock. It stays as the real-clock smoke test.

use jai_inference_rate_limiter_adapter::test_clock::FakeClock;
use jai_inference_rate_limiter_adapter::{Config, RateLimiter};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn rpm_allows_up_to_limit_then_blocks() {
    let config = Config::builder()
        .max_concurrent(10)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(3)
        .build();
    let rl = RateLimiter::new(config);

    let _s1 = rl.try_acquire().expect("request 1");
    drop(_s1);
    let _s2 = rl.try_acquire().expect("request 2");
    drop(_s2);
    let _s3 = rl.try_acquire().expect("request 3");
    drop(_s3);

    assert!(
        rl.try_acquire().is_none(),
        "4th request within the window must be rate limited"
    );
}

#[test]
fn rpm_and_concurrency_compose() {
    // Concurrency limit tighter than RPM: both must hold.
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(100)
        .build();
    let rl = RateLimiter::new(config);

    let _a = rl.try_acquire().expect("concurrent 1");
    let _b = rl.try_acquire().expect("concurrent 2");
    // RPM budget available, but concurrency is exhausted
    assert!(
        rl.try_acquire().is_none(),
        "concurrency limit must hold even with RPM budget left"
    );
    drop(_b);
    assert!(
        rl.try_acquire().is_some(),
        "freed concurrency allows a request"
    );
}

#[test]
fn rpm_blocks_when_concurrency_free() {
    // RPM tighter than concurrency: RPM must hold.
    let config = Config::builder()
        .max_concurrent(10)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(2)
        .build();
    let rl = RateLimiter::new(config);

    let _a = rl.try_acquire().expect("request 1");
    drop(_a);
    let _b = rl.try_acquire().expect("request 2");
    drop(_b);

    assert!(
        rl.try_acquire().is_none(),
        "RPM limit must hold even with all concurrency free"
    );
}

#[test]
fn rpm_window_slides() {
    // Fake clock (S4/T2): the window slides on a clock advance, no sleep.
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

    let _a = rl.try_acquire().expect("request 1");
    drop(_a);
    let _b = rl.try_acquire().expect("request 2");
    drop(_b);
    assert!(rl.try_acquire().is_none(), "window full");

    // Advance the clock past both timestamps — the window slides.
    clock.advance(Duration::from_millis(150));
    assert!(
        rl.try_acquire().is_some(),
        "old timestamps must leave the window"
    );
}

#[test]
fn rpm_acquire_blocks_until_window_slides() {
    // Real-clock smoke test (kept on purpose): the blocking acquire parks on
    // a condvar whose wait is real time — a fake clock cannot drive it — so
    // this path keeps the real clock and the real window slide.
    let config = Config::builder()
        .max_concurrent(10)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(2)
        .rate_window(Duration::from_millis(200))
        .build();
    let rl = RateLimiter::new(config);

    let _a = rl.try_acquire().expect("request 1");
    drop(_a);
    let _b = rl.try_acquire().expect("request 2");
    drop(_b);

    // acquire() must park and succeed as soon as the window slides
    let start = std::time::Instant::now();
    let slot = rl.acquire().expect("acquire after window slides");
    let elapsed = start.elapsed();
    drop(slot);

    assert!(
        elapsed >= Duration::from_millis(150),
        "acquire must wait for the window, got {:?}",
        elapsed
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "acquire must not wait forever, got {:?}",
        elapsed
    );
}

#[test]
fn rpm_disabled_by_default() {
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_secs(30))
        .build();
    let rl = RateLimiter::new(config);

    for i in 0..50 {
        let slot = rl.try_acquire().unwrap_or_else(|| panic!("iter {i}"));
        drop(slot);
    }
}
