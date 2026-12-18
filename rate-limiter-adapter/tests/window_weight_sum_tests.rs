//! S5 (F5) running-sum pins: the window's weight sum is kept as a running
//! sum maintained on grant and expiry, and every public read of it —
//! `stats().rpm_used` / `rpm_remaining`, `rate_limit_snapshot()`,
//! `admission()` and the `try_acquire_cost` refusals — reports the values a
//! full-deque sum would report.
//!
//! What this file actually pins (S8 correction: the header once claimed a
//! differential harness against the previous implementation lived here; it
//! does not, and a committed test never reads git history): every sequence
//! below is a behaviour-level pin through the public API — weighted grants,
//! expiries, refusals, zero/limit edges and runtime limit changes — with the
//! expected sum written out explicitly at each step, so a regression of the
//! running sum (a missed add, a missed subtract, a stale read) changes an
//! observed value. Every assertion goes through the public API — nothing
//! under `src/` is reached into. Tests that let the real clock slide the
//! window use generous margins, exactly like `weighted_cost_tests.rs`.

use jai_inference_rate_limiter_adapter::{AcquireError, Admission, Config, RateLimiter};
use std::num::NonZeroU32;
use std::time::Duration;

const TTL: Duration = Duration::from_secs(30);

fn cost(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("test costs are non-zero")
}

fn rpm_config(limit: usize, window: Duration) -> Config {
    Config::builder()
        .max_concurrent(10)
        .slot_ttl(TTL)
        .max_requests_per_minute(limit)
        .rate_window(window)
        .build()
}

#[test]
fn weighted_grants_and_refusals_read_the_same_sum_as_the_full_resum() {
    let window = Duration::from_secs(60);
    let rl = RateLimiter::new(rpm_config(9, window));

    // Empty window: every read reports zero used / full budget, no edge.
    let snap = rl.rate_limit_snapshot().expect("RPM on");
    assert_eq!((snap.limit, snap.remaining, snap.reset_after), (9, 9, None));
    assert_eq!(
        (
            rl.stats().rpm_used,
            rl.stats().rpm_remaining,
            rl.stats().rpm_limit
        ),
        (Some(0), Some(9), Some(9))
    );
    assert!(matches!(rl.admission(), Admission::Ready));

    // Grant cost 3, then cost 4: the running sum must read 7 / 2.
    let a = rl
        .try_acquire_cost(cost(3))
        .expect("cost 3 on an empty window");
    assert_eq!(rl.stats().rpm_used, Some(3));
    let b = rl.try_acquire_cost(cost(4)).expect("cost 4 (3+4 = 7 <= 9)");
    assert_eq!(
        (rl.stats().rpm_used, rl.stats().rpm_remaining),
        (Some(7), Some(2))
    );
    let snap = rl.rate_limit_snapshot().unwrap();
    assert_eq!(snap.remaining, 2);
    assert!(
        snap.reset_after.is_some(),
        "grants inside the window report a slide edge"
    );
    // Cost 1 still fits (7+1 = 8 <= 9): the probe stays Ready.
    assert!(matches!(rl.admission(), Admission::Ready));

    // Refusals spend nothing: cost 3 (7+3 > 9) is refused and the sum stays.
    assert!(rl.try_acquire_cost(cost(3)).is_none());
    assert_eq!(rl.stats().rpm_used, Some(7));

    // Cost 2 fills the window exactly (7+2 = 9).
    let c = rl
        .try_acquire_cost(cost(2))
        .expect("cost 2 fills the window");
    assert_eq!(
        (rl.stats().rpm_used, rl.stats().rpm_remaining),
        (Some(9), Some(0))
    );
    let snap = rl.rate_limit_snapshot().unwrap();
    assert_eq!(snap.remaining, 0);
    assert!(snap.reset_after.is_some());

    // Full window: every further grant is refused and the probe reports the
    // exact earliest slide edge for a cost-1 grant.
    assert!(rl.try_acquire_cost(cost(1)).is_none());
    match rl.admission() {
        Admission::RateLimited { retry_after } => {
            assert!(retry_after > Duration::ZERO);
            assert!(retry_after <= window);
        }
        other => panic!("full window must report RateLimited, got {other:?}"),
    }

    // A cost above the limit can never be admitted: refused at once with
    // CostTooLarge, nothing spent.
    assert!(matches!(
        rl.acquire_cost(cost(10)),
        Err(AcquireError::CostTooLarge(_))
    ));
    assert_eq!(rl.stats().rpm_used, Some(9));

    drop(a);
    drop(b);
    drop(c);
}

#[test]
fn expiry_subtracts_the_weight_and_the_window_reads_empty_again() {
    let rl = RateLimiter::new(rpm_config(5, Duration::from_millis(250)));

    let a = rl.try_acquire_cost(cost(2)).expect("cost 2");
    let b = rl.try_acquire_cost(cost(3)).expect("cost 3 (2+3 = 5)");
    assert_eq!(rl.stats().rpm_used, Some(5));
    assert_eq!(rl.stats().rpm_remaining, Some(0));
    assert!(rl.try_acquire_cost(cost(1)).is_none(), "window full");

    // Both grants leave the window together (same window, recorded within
    // microseconds; the sleep margin is far beyond it).
    std::thread::sleep(Duration::from_millis(400));
    drop(a);
    drop(b);

    assert_eq!(rl.stats().rpm_used, Some(0));
    assert_eq!(rl.stats().rpm_remaining, Some(5));
    let snap = rl.rate_limit_snapshot().unwrap();
    assert_eq!((snap.remaining, snap.reset_after), (5, None));
    assert!(matches!(rl.admission(), Admission::Ready));

    // The empty window takes a cost-5 grant again: the sum restarts at 5.
    let c = rl
        .try_acquire_cost(cost(5))
        .expect("the slid window takes cost 5");
    assert_eq!(rl.stats().rpm_used, Some(5));
    assert_eq!(rl.stats().rpm_remaining, Some(0));
    drop(c);
}

#[test]
fn limit_edges_cost_equals_limit_used_equals_limit_and_rpm_off() {
    // Cost exactly equal to the limit is admitted by an empty window...
    let rl = RateLimiter::new(rpm_config(4, Duration::from_secs(60)));
    let a = rl
        .try_acquire_cost(cost(4))
        .expect("cost == limit on an empty window");
    assert_eq!(rl.stats().rpm_used, Some(4));
    // ...and used == limit refuses every further weight.
    assert!(rl.try_acquire_cost(cost(1)).is_none());
    assert_eq!(rl.stats().rpm_remaining, Some(0));

    // A cost above the limit: refused at once, nothing spent.
    assert!(matches!(
        rl.acquire_cost(cost(5)),
        Err(AcquireError::CostTooLarge(_))
    ));
    assert_eq!(rl.stats().rpm_used, Some(4));
    drop(a);

    // RPM off: every rate read is None and any cost is accepted by capacity
    // alone (the zero edge of the window: no window, no sum).
    let off = RateLimiter::new(Config::builder().max_concurrent(2).slot_ttl(TTL).build());
    assert_eq!(off.stats().rpm_used, None);
    assert_eq!(off.stats().rpm_remaining, None);
    assert!(off.rate_limit_snapshot().is_none());
    for _ in 0..5 {
        let s = off
            .try_acquire_cost(cost(1000))
            .expect("RPM off: capacity alone admits any cost");
        drop(s);
    }
}

#[test]
fn runtime_limit_change_keeps_the_grants_and_saturates_remaining() {
    let rl = RateLimiter::new(rpm_config(5, Duration::from_secs(60)));
    let a = rl.try_acquire_cost(cost(3)).expect("cost 3");
    assert_eq!(rl.stats().rpm_used, Some(3));

    // Lowering below the live weight keeps the grants: the running sum stays
    // 3 and the remaining budget saturates to 0.
    rl.set_max_requests_per_minute(Some(2))
        .expect("lower the limit");
    assert_eq!(
        (
            rl.stats().rpm_used,
            rl.stats().rpm_remaining,
            rl.stats().rpm_limit
        ),
        (Some(3), Some(0), Some(2))
    );
    assert_eq!(rl.rate_limit_snapshot().unwrap().remaining, 0);
    assert!(rl.try_acquire_cost(cost(1)).is_none());

    // Raising back admits again: the same sum reads against the new limit.
    rl.set_max_requests_per_minute(Some(4))
        .expect("raise the limit");
    assert_eq!(
        (rl.stats().rpm_used, rl.stats().rpm_remaining),
        (Some(3), Some(1))
    );
    let b = rl
        .try_acquire_cost(cost(1))
        .expect("the raised budget admits cost 1");
    assert_eq!(rl.stats().rpm_used, Some(4));
    drop(a);
    drop(b);
}
