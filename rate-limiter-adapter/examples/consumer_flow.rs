//! Consumer example: the supported public surface of
//! `jai-inference-rate-limiter-adapter` in one runnable program.
//!
//! ```sh
//! cargo run -p jai-inference-rate-limiter-adapter --example consumer_flow
//! ```
//!
//! Everything here comes from the crate root (`Config`, `ConfigError`,
//! `RateLimiter`, `AcquireError`) plus `std`: no internals, no `unsafe`,
//! no third-party crates. It is the same flow the integration test
//! `tests/consumer_api_tests.rs` asserts.
//!
//! Two contract points worth repeating:
//!
//! - `Builder::build()` **panics** on invalid configuration by contract;
//!   `Builder::try_build()` is the non-panicking path and returns
//!   `ConfigError`. This program only ever calls `try_build`, so it never
//!   depends on catching a panic.
//! - A reclaimed lease is **not** proof that the underlying request stopped.
//!   `Slot::extend` keeps a legitimately long request's lease alive, and
//!   reclaim frees logical capacity only. Enforcing the real HTTP timeout is
//!   the caller's job.

use jai_inference_rate_limiter_adapter::{AcquireError, Config, RateLimiter};
use std::time::{Duration, Instant};

fn main() {
    validation_errors();
    lease_lifecycle();
    acquisition_timeout();
}

/// `try_build()` reports degenerate configurations as `ConfigError` instead
/// of panicking the way `build()` would.
fn validation_errors() {
    println!("1. try_build() rejects a degenerate configuration without panicking");

    let attempts = [
        (
            "max_concurrent(0)",
            Config::builder().max_concurrent(0).try_build(),
        ),
        (
            "slot_ttl(Duration::ZERO)",
            Config::builder().slot_ttl(Duration::ZERO).try_build(),
        ),
        (
            "rate_window(Duration::ZERO)",
            Config::builder().rate_window(Duration::ZERO).try_build(),
        ),
        (
            "max_requests_per_minute(0)",
            Config::builder().max_requests_per_minute(0).try_build(),
        ),
    ];

    for (label, result) in attempts {
        match result {
            Ok(_) => println!("   {label}: unexpected, the config was accepted"),
            Err(err) => println!("   {label}: Err({err:?}) -> {err}"),
        }
    }
    println!();
}

/// Acquire a lease, renew it while the request is legitimately long, then let
/// TTL reclamation take over once it is genuinely stale.
fn lease_lifecycle() {
    println!("2. acquire -> extend -> stats() -> reclaim");

    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_millis(120))
        .try_build()
        .expect("this configuration is valid");
    let rl = RateLimiter::new(config);
    println!(
        "   configured: max_concurrent=1 slot_ttl=120ms rpm={:?}",
        rl.stats().rpm_limit
    );

    let lease = rl.acquire().expect("the only slot is free");
    report("after acquire", &rl);
    // Real clock: the TTL deadline is measured against Instant.
    std::thread::sleep(Duration::from_millis(200));

    lease.extend(Duration::from_millis(400));
    println!("   extend(400ms) past the original 120ms TTL");
    println!("   reclaim() now reaps {} lease(s)", rl.reclaim());
    println!(
        "   try_acquire() while the extended lease is live: {}",
        rl.try_acquire().is_some()
    );

    // Real clock: the extended deadline is now past.
    std::thread::sleep(Duration::from_millis(350));
    println!(
        "   reclaim() after the extended deadline: {} lease(s)",
        rl.reclaim()
    );
    report("after reclaim", &rl);
    drop(lease); // late drop of a reclaimed lease: a no-op by generation guard
    println!(
        "   try_acquire() after reclaiming: {}",
        rl.try_acquire().is_some()
    );
    println!();
}

/// A bounded acquisition gives up with `AcquireError::TimedOut` instead of
/// hanging, and consumes no rate token by doing so.
fn acquisition_timeout() {
    println!("3. try_acquire_for() times out with AcquireError::TimedOut");

    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_secs(30))
        .max_requests_per_minute(4)
        .rate_window(Duration::from_secs(1))
        .try_build()
        .expect("this configuration is valid");
    let rl = RateLimiter::new(config);

    let held = rl.acquire().expect("the only slot is free");
    let started = Instant::now();
    match rl.try_acquire_for(Duration::from_millis(150)) {
        Ok(_) => println!("   unexpected: capacity was granted while this thread holds it"),
        Err(AcquireError::TimedOut(_)) => {
            println!(
                "   Err(AcquireError::TimedOut) after {:?} (asked for 150ms)",
                started.elapsed()
            )
        }
        Err(other) => println!("   unexpected error variant: {other}"),
    }
    report("after the timeout", &rl);
    drop(held);

    let lease = rl
        .try_acquire_for(Duration::from_secs(1))
        .expect("released capacity is granted");
    report("after the grant", &rl);
    drop(lease);
}

/// One line per observable counter, so a reader can see what `stats()` says
/// at each point in the flow.
fn report(label: &str, rl: &RateLimiter) {
    let s = rl.stats();
    println!(
        "   {label}: active={} available={} waiting={} expired_total={} rpm={:?}/{:?}",
        s.active, s.available, s.waiting, s.expired_total, s.rpm_used, s.rpm_limit
    );
}
