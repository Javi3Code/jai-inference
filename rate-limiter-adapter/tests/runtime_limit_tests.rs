//! S4 runtime limit setters: `set_max_concurrent` / `set_max_requests_per_minute`
//! change the effective limits at runtime, alongside the `set_enforced`
//! kill switch. Additive (S8): existing fields, methods and semantics are
//! untouched; `Stats` gains the `max_concurrent` field and the existing
//! `rpm_limit` / `rate_limit_snapshot().limit` now report the effective
//! limit. Every assertion goes through the public API.
//!
//! Invariants pinned here (concurrency is the high-risk surface):
//! - lowering the concurrency limit never orphans in-flight leases: they
//!   keep full lease semantics (drop, `extend`, TTL reclaim, generation
//!   guard) and `in_use` stays consistent;
//! - raising it wakes parked waiters;
//! - class reserves are recomputed from the effective limit;
//! - the RPM limit change takes effect in the sliding window immediately;
//! - degenerate values (0 concurrency, 0 RPM, absurd RPM) are rejected
//!   with `ConfigError` and change nothing.

mod common;

use jai_inference_rate_limiter_adapter::{
    AcquireError, Admission, ClassSpec, Config, ConfigError, RateLimiter,
};
use std::num::NonZeroU32;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);

/// The weighted cost helper (R2): test costs are non-zero by construction.
fn cost(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("test costs are non-zero")
}

/// Run `f` on a bounded thread and require a result within `bound`.
/// A caller that parks instead of returning fails here with a timeout
/// instead of stalling the suite.
fn within<T: Send + 'static>(
    bound: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ()> {
    let (tx, rx) = mpsc::channel();
    let _handle = common::spawn_bounded(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(bound).map_err(|_| ())
}

/// Spin until `pred` holds, failing on a bounded deadline instead of
/// hanging forever.
fn wait_for(bound: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + bound;
    while !pred() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn limiter(max_concurrent: usize, rpm: Option<usize>) -> RateLimiter {
    let mut builder = Config::builder()
        .max_concurrent(max_concurrent)
        .slot_ttl(TTL);
    if let Some(limit) = rpm {
        builder = builder.max_requests_per_minute(limit);
    }
    RateLimiter::new(builder.build())
}

// ---------------------------------------------------------------------------
// Concurrency setter
// ---------------------------------------------------------------------------

#[test]
fn set_max_concurrent_lower_blocks_new_admissions_but_keeps_in_flight_slots() {
    let rl = limiter(4, None);
    let s1 = rl.try_acquire().expect("slot 1");
    let s2 = rl.try_acquire().expect("slot 2");
    let s3 = rl.try_acquire().expect("slot 3");
    let _s4 = rl.try_acquire().expect("slot 4");

    rl.set_max_concurrent(2).expect("2 is a valid limit");

    // The effective limit is observable through Stats.
    let stats = rl.stats();
    assert_eq!(stats.max_concurrent, 2, "Stats reports the effective limit");
    assert_eq!(stats.active, 4, "in-flight leases are untouched");
    assert_eq!(stats.available, 0, "available saturates past the new limit");

    // No new admission while in_use >= the lowered limit.
    assert!(
        rl.try_acquire().is_none(),
        "capacity is full at the new limit"
    );

    // In-flight leases keep full semantics: extend renews, drop releases.
    s1.extend(Duration::from_secs(5));
    drop(s1);
    drop(s2);
    drop(s3);
    let stats = rl.stats();
    assert_eq!(stats.active, 1, "only the untouched lease remains");
    assert_eq!(stats.expired_total, 0, "no lease was reclaimed");

    // With in_use below the new limit, admission works again.
    let _again = rl.try_acquire().expect("capacity below the new limit");
}

#[test]
fn set_max_concurrent_raise_admits_more_immediately() {
    let rl = limiter(1, None);
    let _held = rl.try_acquire().expect("slot 1");
    assert!(rl.try_acquire().is_none(), "full at the configured limit");

    rl.set_max_concurrent(3).expect("3 is a valid limit");
    assert_eq!(rl.stats().max_concurrent, 3);
    let _a = rl.try_acquire().expect("raised limit admits slot 2");
    let _b = rl.try_acquire().expect("raised limit admits slot 3");
    assert!(rl.try_acquire().is_none(), "full again at the raised limit");
}

#[test]
fn set_max_concurrent_raise_wakes_a_parked_waiter() {
    let rl = limiter(1, None);
    let _held = rl.try_acquire().expect("slot 1");

    // Park a blocking acquire on the full pool.
    let rl2 = rl.clone();
    let waiter = common::spawn_bounded(move || rl2.acquire());
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 1),
        "the waiter must park"
    );

    // Raising the limit must wake it — no lost wake, no bounded-park wait.
    rl.set_max_concurrent(2).expect("2 is a valid limit");
    let slot = within(Duration::from_secs(5), move || {
        waiter.join().expect("waiter thread")
    })
    .expect("the raised limit must wake the parked waiter");
    drop(slot);
    assert_eq!(rl.stats().waiting, 0, "the queue drains after the wake");
}

#[test]
fn set_max_concurrent_zero_is_rejected_and_changes_nothing() {
    let rl = limiter(2, None);
    let s1 = rl.try_acquire().expect("slot 1");
    let s2 = rl.try_acquire().expect("slot 2");
    assert!(rl.try_acquire().is_none(), "full at the configured limit");

    let err = rl
        .set_max_concurrent(0)
        .expect_err("0 concurrency is degenerate");
    assert!(matches!(err, ConfigError::ZeroMaxConcurrent), "got {err:?}");

    // Nothing changed: the limit, the admission behavior and the counters.
    assert_eq!(rl.stats().max_concurrent, 2);
    assert!(rl.try_acquire().is_none(), "still full at the old limit");
    drop(s1);
    drop(s2);
    assert!(rl.try_acquire().is_some(), "the old limit still admits");
}

#[test]
fn lowered_concurrency_does_not_orphan_zombie_reclaim() {
    // Short TTL: the in-flight leases become zombies.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(Duration::from_millis(50))
            .build(),
    );
    let s1 = rl.try_acquire().expect("slot 1");
    let _s2 = rl.try_acquire().expect("slot 2");
    let _s3 = rl.try_acquire().expect("slot 3");
    let _s4 = rl.try_acquire().expect("slot 4");

    // Lower below in_use: the zombies must still reclaim normally.
    rl.set_max_concurrent(1).expect("1 is a valid limit");
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        rl.reclaim(),
        4,
        "every zombie reclaims at the lowered limit"
    );
    let stats = rl.stats();
    assert_eq!(stats.active, 0);
    assert_eq!(stats.expired_total, 4);
    assert_eq!(stats.available, 1, "available follows the lowered limit");

    // A stale drop after reclaim is a no-op (generation guard): it must
    // not resurrect capacity or corrupt the counters.
    drop(s1);
    let stats = rl.stats();
    assert_eq!(stats.active, 0, "the stale drop changed nothing");
    assert_eq!(stats.expired_total, 4);

    // The pool admits again under the lowered limit.
    let _again = rl.try_acquire().expect("capacity below the lowered limit");
    assert!(rl.try_acquire().is_none(), "bounded at the lowered limit");
}

#[test]
fn set_max_concurrent_recomputes_class_reserves() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .class(ClassSpec {
                name: "interactive".to_string(),
                reserved_permille: 400,
            })
            .build(),
    );
    // At 10 slots "interactive" reserves 4; fill its reserve (holding the
    // leases — a dropped slot returns its capacity at once).
    let mut held = Vec::new();
    for i in 0..4 {
        held.push(
            rl.try_acquire_class("interactive")
                .unwrap_or_else(|| panic!("interactive slot {i}")),
        );
    }
    // A 5th interactive acquire is refused: its reserve is full.
    assert!(
        rl.try_acquire_class("interactive").is_none(),
        "the class reserve holds at the configured limit"
    );

    // Raising to 20 recomputes the reserve to 8 (400 per mille of 20).
    rl.set_max_concurrent(20).expect("20 is a valid limit");
    assert_eq!(rl.stats().max_concurrent, 20);
    for i in 4..8 {
        held.push(
            rl.try_acquire_class("interactive")
                .unwrap_or_else(|| panic!("interactive slot {i} after the raise")),
        );
    }
    assert!(
        rl.try_acquire_class("interactive").is_none(),
        "the recomputed reserve (8) holds"
    );
    // The shared tier keeps the rest (20 - 8 = 12) and still admits.
    assert!(rl.try_acquire().is_some(), "the shared tier admits");
}

// ---------------------------------------------------------------------------
// RPM limit setter
// ---------------------------------------------------------------------------

#[test]
fn set_rpm_limit_lower_takes_effect_in_the_window() {
    let rl = limiter(10, Some(100));
    for _ in 0..3 {
        drop(rl.try_acquire().expect("cost-1 grant"));
    }
    assert_eq!(rl.stats().rpm_limit, Some(100));
    assert_eq!(rl.stats().rpm_used, Some(3));

    rl.set_max_requests_per_minute(Some(2))
        .expect("2 is a valid RPM limit");

    let stats = rl.stats();
    assert_eq!(
        stats.rpm_limit,
        Some(2),
        "Stats reports the effective RPM limit"
    );
    assert_eq!(stats.rpm_used, Some(3), "the window keeps its grants");
    assert_eq!(
        stats.rpm_remaining,
        Some(0),
        "used exceeds the new limit: saturates"
    );
    assert_eq!(
        rl.rate_limit_snapshot().map(|s| s.limit),
        Some(2),
        "the snapshot reports the effective limit"
    );

    // The window is full for a cost-1 grant: used (3) > limit (2).
    assert!(
        rl.try_acquire().is_none(),
        "the lowered limit refuses at once"
    );
    assert!(matches!(rl.admission(), Admission::RateLimited { .. }));
}

#[test]
fn set_rpm_limit_raise_admits_immediately() {
    let rl = limiter(10, Some(2));
    drop(rl.try_acquire().expect("grant 1"));
    drop(rl.try_acquire().expect("grant 2"));
    assert!(rl.try_acquire().is_none(), "the window is full at 2");

    rl.set_max_requests_per_minute(Some(5))
        .expect("5 is a valid RPM limit");
    assert_eq!(rl.stats().rpm_limit, Some(5));
    let _granted = rl.try_acquire().expect("the raised limit admits at once");
}

#[test]
fn set_rpm_limit_none_disables_and_some_reenables() {
    // A limiter configured WITHOUT RPM limiting.
    let rl = limiter(4, None);
    assert_eq!(rl.stats().rpm_limit, None);
    assert!(rl.rate_limit_snapshot().is_none());

    // Enable RPM limiting at runtime.
    rl.set_max_requests_per_minute(Some(3))
        .expect("Some(3) is a valid RPM limit");
    assert_eq!(rl.stats().rpm_limit, Some(3));
    assert!(rl.rate_limit_snapshot().is_some());
    for i in 0..3 {
        drop(rl.try_acquire().unwrap_or_else(|| panic!("grant {i}")));
    }
    assert!(rl.try_acquire().is_none(), "the enabled limit holds");

    // Disable RPM limiting at runtime: any cost is accepted by capacity.
    rl.set_max_requests_per_minute(None)
        .expect("None disables RPM");
    assert_eq!(rl.stats().rpm_limit, None);
    assert_eq!(rl.stats().rpm_used, None);
    assert!(rl.rate_limit_snapshot().is_none());
    for i in 0..10 {
        let slot = rl
            .try_acquire()
            .unwrap_or_else(|| panic!("grant {i} after disabling RPM"));
        drop(slot);
    }
}

#[test]
fn set_rpm_limit_invalid_values_are_rejected_and_change_nothing() {
    let rl = limiter(10, Some(5));

    let err = rl
        .set_max_requests_per_minute(Some(0))
        .expect_err("0 RPM is degenerate");
    assert!(
        matches!(err, ConfigError::ZeroMaxRequestsPerMinute),
        "got {err:?}"
    );

    let err = rl
        .set_max_requests_per_minute(Some(usize::MAX))
        .expect_err("usize::MAX RPM would abort the window allocation");
    assert!(
        matches!(err, ConfigError::MaxRequestsPerMinuteTooLarge { .. }),
        "got {err:?}"
    );

    // Nothing changed: the old limit still governs.
    assert_eq!(rl.stats().rpm_limit, Some(5));
    for _ in 0..5 {
        drop(rl.try_acquire().expect("grant within the old limit"));
    }
    assert!(rl.try_acquire().is_none(), "the old limit still holds");
}

#[test]
fn set_rpm_limit_raise_wakes_a_rate_blocked_waiter() {
    let rl = limiter(10, Some(1));
    drop(rl.try_acquire().expect("grant 1 fills the window"));
    assert!(rl.try_acquire().is_none(), "the window is full");

    // Park a blocking acquire on the exhausted budget.
    let rl2 = rl.clone();
    let waiter = common::spawn_bounded(move || rl2.acquire());
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 1),
        "the waiter must park"
    );

    // Raising the RPM limit must wake it before the window slides.
    rl.set_max_requests_per_minute(Some(4))
        .expect("4 is a valid RPM limit");
    let slot = within(Duration::from_secs(5), move || {
        waiter.join().expect("waiter thread")
    })
    .expect("the raised RPM limit must wake the parked waiter");
    drop(slot);
    assert_eq!(rl.stats().waiting, 0);
}

// ---------------------------------------------------------------------------
// RPM lowering below a parked waiter's weighted cost (S6/T6)
// ---------------------------------------------------------------------------

#[test]
fn lowering_rpm_below_a_parked_waiter_cost_retires_it_promptly() {
    // A cost-5 grant holds the window (5 of 10 units) and its slot for the
    // whole test — the holder is never released.
    let rl = limiter(4, Some(10));
    let holder = rl.try_acquire_cost(cost(5)).expect("cost 5 fits");
    assert_eq!(rl.stats().rpm_used, Some(5));

    // Park a blocking cost-8 acquire: 5 + 8 > 10, so it holds the head
    // position on the rate budget (the 60 s window and the 30 s TTL are
    // far beyond the bounds below — a waiter that sleeps until either
    // fails this test).
    let rl2 = rl.clone();
    let waiter = common::spawn_bounded(move || rl2.acquire_cost(cost(8)));
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 1),
        "the waiter must park"
    );

    // Lower the RPM limit below the waiter's cost: the grant can never be
    // admitted. The waiter must retire promptly with `CostTooLarge`
    // carrying the current limit and its cost — no debit, no stale ticket,
    // no sleeping until a timeout or the TTL.
    rl.set_max_requests_per_minute(Some(6))
        .expect("6 is a valid RPM limit");
    let result = within(Duration::from_secs(5), move || {
        waiter.join().expect("waiter thread")
    })
    .expect("the lowered limit must wake the parked waiter");
    match result {
        Err(AcquireError::CostTooLarge(err)) => {
            assert_eq!(err.cost.get(), 8, "the error carries the waiter's cost");
            assert_eq!(err.limit, 6, "the error carries the current limit");
        }
        other => panic!("expected CostTooLarge, got {other:?}"),
    }

    // Nothing spent and no stale ticket left behind: the window keeps its
    // grants (the retired waiter recorded no token), the queue drained, and
    // the pool still admits with the holder still held.
    assert_eq!(
        rl.stats().rpm_used,
        Some(5),
        "the retired waiter spent nothing"
    );
    assert_eq!(rl.stats().waiting, 0, "no stale ticket remains");
    assert_eq!(
        rl.stats().timed_out_total,
        0,
        "a CostTooLarge retirement is not a timeout"
    );
    drop(holder);
    let _again = rl
        .try_acquire()
        .expect("the pool admits after the retirement");
}

#[test]
fn lowering_rpm_below_a_parked_waiter_cost_retires_a_timed_acquire_promptly() {
    let rl = limiter(4, Some(10));
    let holder = rl.try_acquire_cost(cost(5)).expect("cost 5 fits");

    // A 30 s bounded cost-8 acquire: it parks on the rate budget like the
    // blocking case. With the limit lowered below its cost it must retire
    // with `CostTooLarge` — not sleep until its own deadline and report
    // `TimedOut`.
    let rl2 = rl.clone();
    let waiter =
        common::spawn_bounded(move || rl2.try_acquire_for_cost(Duration::from_secs(30), cost(8)));
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 1),
        "the waiter must park"
    );

    rl.set_max_requests_per_minute(Some(6))
        .expect("6 is a valid RPM limit");
    let result = within(Duration::from_secs(5), move || {
        waiter.join().expect("waiter thread")
    })
    .expect("the lowered limit must wake the timed waiter");
    match result {
        Err(AcquireError::CostTooLarge(err)) => {
            assert_eq!(err.cost.get(), 8, "the error carries the waiter's cost");
            assert_eq!(err.limit, 6, "the error carries the current limit");
        }
        other => panic!("expected CostTooLarge, got {other:?}"),
    }

    assert_eq!(
        rl.stats().rpm_used,
        Some(5),
        "the retired waiter spent nothing"
    );
    assert_eq!(rl.stats().waiting, 0, "no stale ticket remains");
    assert_eq!(
        rl.stats().timed_out_total,
        0,
        "a CostTooLarge retirement is not a timeout"
    );
    drop(holder);
}

#[test]
fn lowering_rpm_retires_a_non_head_invalid_waiter_without_stranding_others() {
    // Two waiters park behind a cost-5 grant (window 5 of 10): the head
    // asks cost 6 (5 + 6 > 10 — budget-blocked, valid cost) and the
    // non-head asks cost 8. Lowering the limit to 7 makes the non-head's
    // cost too large: it must retire promptly while the valid head keeps
    // its bounded park — and admitting the head later must not be stranded
    // by the non-head's retirement.
    let rl = limiter(4, Some(10));
    let holder = rl.try_acquire_cost(cost(5)).expect("cost 5 fits");

    let rl2 = rl.clone();
    let head = common::spawn_bounded(move || rl2.acquire_cost(cost(6)));
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 1),
        "the head waiter must park"
    );
    let rl3 = rl.clone();
    let tail = common::spawn_bounded(move || rl3.acquire_cost(cost(8)));
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 2),
        "the non-head waiter must park behind the head"
    );

    // Lower 10 -> 7: the non-head's cost (8) exceeds it, the head's (6)
    // does not. The non-head retires with CostTooLarge; the head keeps
    // waiting (5 + 6 > 7 still blocks it).
    rl.set_max_requests_per_minute(Some(7))
        .expect("7 is a valid RPM limit");
    let tail_result = within(Duration::from_secs(5), move || {
        tail.join().expect("tail thread")
    })
    .expect("the lowered limit must wake the non-head waiter");
    match tail_result {
        Err(AcquireError::CostTooLarge(err)) => {
            assert_eq!(err.cost.get(), 8);
            assert_eq!(err.limit, 7);
        }
        other => panic!("expected CostTooLarge for the non-head, got {other:?}"),
    }
    assert_eq!(
        rl.stats().waiting,
        1,
        "the valid head keeps waiting — it was not retired or stranded"
    );
    assert_eq!(
        rl.stats().rpm_used,
        Some(5),
        "the retired waiter spent nothing"
    );

    // Raising the budget back admits the head through the existing wake
    // path: the non-head's retirement left no stale ticket behind.
    rl.set_max_requests_per_minute(Some(11))
        .expect("11 is a valid RPM limit");
    let _slot = within(Duration::from_secs(5), move || {
        head.join().expect("head thread")
    })
    .expect("the raised limit admits the head waiter");
    assert_eq!(rl.stats().waiting, 0);
    drop(holder);
}

#[test]
fn lowering_rpm_above_a_parked_waiter_cost_keeps_it_waiting() {
    // PRESERVE: the retirement applies only when the cost exceeds the new
    // limit. A waiter whose cost still fits keeps its bounded park
    // (head-of-line on the budget) exactly as before and admits on a later
    // raise.
    let rl = limiter(4, Some(10));
    let holder = rl.try_acquire_cost(cost(8)).expect("cost 8 fits");

    let rl2 = rl.clone();
    let waiter = common::spawn_bounded(move || rl2.acquire_cost(cost(4)));
    assert!(
        wait_for(Duration::from_secs(5), || rl.stats().waiting == 1),
        "the waiter must park"
    );

    // Lower 10 -> 6: the cost (4) still fits the limit, so the waiter is
    // NOT retired — it keeps waiting (8 + 4 > 6 keeps it blocked).
    rl.set_max_requests_per_minute(Some(6))
        .expect("6 is a valid RPM limit");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        rl.stats().waiting,
        1,
        "a cost that still fits the limit keeps waiting"
    );

    // Raising the budget back admits it through the existing wake path.
    rl.set_max_requests_per_minute(Some(12))
        .expect("12 is a valid RPM limit");
    let _slot = within(Duration::from_secs(5), move || {
        waiter.join().expect("waiter thread")
    })
    .expect("the raised limit admits the waiter");
    assert_eq!(rl.stats().waiting, 0);
    drop(holder);
}

// ---------------------------------------------------------------------------
// Baseline + concurrency smoke
// ---------------------------------------------------------------------------

#[test]
fn stats_reports_configured_limits_without_any_setter() {
    // PRESERVE: a limiter nobody touched reports its configured limits —
    // the new Stats field and the existing rpm fields agree with Config.
    let rl = limiter(7, Some(42));
    let stats = rl.stats();
    assert_eq!(stats.max_concurrent, 7);
    assert_eq!(stats.rpm_limit, Some(42));
    assert_eq!(stats.available, 7);
    assert_eq!(rl.rate_limit_snapshot().map(|s| s.limit), Some(42));
}

#[test]
fn concurrent_setters_never_break_admission_invariants() {
    // Concurrency smoke (high-risk surface): setters racing acquire paths
    // must never hang, panic, or let the pool exceed the largest limit it
    // ever held. Enforced mode throughout: in_use may transiently exceed a
    // *lowered* limit only through leases admitted before the lowering —
    // never beyond the maximum limit ever set.
    let rl = limiter(8, Some(1000));
    let max_ever: usize = 16;

    let workers: Vec<_> = (0..6)
        .map(|_| {
            let rl = rl.clone();
            common::spawn_bounded(move || {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut admitted = 0usize;
                while Instant::now() < deadline {
                    match rl.try_acquire_for(Duration::from_millis(20)) {
                        Ok(slot) => {
                            admitted += 1;
                            drop(slot);
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(1)),
                    }
                }
                admitted
            })
        })
        .collect();

    let setter = rl.clone();
    let mut toggler = Some(common::spawn_bounded(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut flip = false;
        while Instant::now() < deadline {
            flip = !flip;
            let _ = setter.set_max_concurrent(if flip { 2 } else { max_ever });
            let _ = setter.set_max_requests_per_minute(if flip { Some(50) } else { None });
            std::thread::sleep(Duration::from_millis(5));
        }
    }));

    // Every worker finishes within its bound: no hang under racing setters.
    let mut total = 0usize;
    for worker in workers {
        total += within(Duration::from_secs(10), move || {
            worker.join().expect("worker")
        })
        .expect("no worker may hang");
    }
    let _ = toggler.take().map(|h| h.join());

    let stats = rl.stats();
    assert!(
        stats.active <= max_ever,
        "active {} exceeded the maximum limit ever set ({max_ever})",
        stats.active
    );
    assert!(total > 0, "the pool must have admitted something");
    // Restore a sane state and prove admission still works.
    rl.set_max_concurrent(8).expect("8 is a valid limit");
    rl.set_max_requests_per_minute(Some(1000))
        .expect("1000 is a valid RPM limit");
    assert!(rl.try_acquire().is_some(), "admission works after the race");
}
