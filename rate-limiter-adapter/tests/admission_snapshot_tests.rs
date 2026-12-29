//! R10 admission probe and R5 rate-limit snapshot (S9): `admission()` is a
//! read-only probe following the acquire paths' precedence — parked waiters
//! or full capacity mean `Busy`; otherwise an exhausted rate budget means
//! `RateLimited { retry_after }` with the exact earliest slide edge for a
//! cost-1 grant; otherwise `Ready`. It reports the **enforced** decision:
//! shadow mode and the kill switch are the documented exception to
//! enforcement, and the probe does not reproduce them — it answers what
//! enforcement would decide, which is what orchestration routing needs.
//! `rate_limit_snapshot()` is the cheap header-ready view of the window
//! (`None` when RPM limiting is off), like `Stats`: a snapshot, not a
//! consistent view.
//!
//! Every assertion goes through the public API (`admission`,
//! `rate_limit_snapshot`, `try_acquire`, `try_acquire_cost`, `stats`) —
//! nothing under `src/` is reached into. Tests that let the real clock slide
//! the window name the real-clock dependency and use generous margins; the
//! parked-waiter cases observe `stats().waiting` exactly like
//! `weighted_cost_tests.rs`.

mod common;

use jai_inference_rate_limiter_adapter::{
    AcquireError, Admission, ClassSpec, Config, Mode, RateLimiter,
};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);

fn cost(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("test costs are non-zero")
}

/// Spin until `stats().waiting` reaches `target`, failing on a bounded
/// deadline instead of hanging forever (the same pattern as
/// `weighted_cost_tests.rs`).
fn wait_for_parked(rl: &RateLimiter, target: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while rl.stats().waiting < target {
        assert!(
            Instant::now() < deadline,
            "waiter never parked (waiting={} < {target})",
            rl.stats().waiting
        );
        std::thread::yield_now();
    }
}

/// Real-clock margin helper: the probe runs right after the grant, so the
/// slide edge is at most one full window away and at most a short measurement
/// lag short of it.
fn assert_retry_after_near_window(retry_after: Duration, window: Duration) {
    assert!(
        retry_after <= window,
        "the slide edge is never further than one window ({retry_after:?} > {window:?})"
    );
    let lag = window.saturating_sub(retry_after);
    assert!(
        lag < window / 4,
        "the probe follows the grant immediately: the edge is at most a short lag short of the window ({retry_after:?} vs {window:?})"
    );
}

// ── S9 R10 bullet: admission() returns Ready, Busy (capacity full, parked
// waiter, shadow over capacity) and RateLimited { retry_after } (budget full,
// capacity free) with the exact duration of the earliest slide edge ──

#[test]
fn admission_is_ready_while_capacity_and_budget_are_free() {
    // RPM on, nothing spent: a cost-1 try_acquire would be granted right now.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_millis(500))
            .build(),
    );
    assert_eq!(rl.admission(), Admission::Ready);
    // A partial spend that still leaves a cost-1 unit free is Ready.
    let _s = rl.try_acquire_cost(cost(3)).expect("cost 3 fits");
    assert_eq!(rl.admission(), Admission::Ready, "one unit is still free");
    drop(_s);

    // RPM off: only capacity gates, and it is free.
    let no_rpm = RateLimiter::new(Config::builder().max_concurrent(2).slot_ttl(TTL).build());
    assert_eq!(no_rpm.admission(), Admission::Ready);
}

#[test]
fn admission_is_busy_when_capacity_is_full() {
    // RPM off: capacity alone gates. Two leases on capacity 2 => Busy.
    let rl = RateLimiter::new(Config::builder().max_concurrent(2).slot_ttl(TTL).build());
    let a = rl.try_acquire().expect("first lease");
    assert_eq!(rl.admission(), Admission::Ready, "one slot is still free");
    let b = rl.try_acquire().expect("second lease");
    assert_eq!(rl.admission(), Admission::Busy, "capacity is full");
    drop(a);
    assert_eq!(rl.admission(), Admission::Ready, "a released slot frees it");
    drop(b);
}

#[test]
fn admission_is_busy_while_a_waiter_is_parked() {
    // Capacity full with a parked waiter behind it: Busy either way.
    let rl = RateLimiter::new(Config::builder().max_concurrent(1).slot_ttl(TTL).build());
    let holder = rl.try_acquire().expect("the held lease");
    let rl2 = rl.clone();
    let waiter = common::spawn_bounded(move || rl2.acquire());
    wait_for_parked(&rl, 1);
    assert_eq!(rl.admission(), Admission::Busy);
    drop(holder);
    waiter
        .join()
        .expect("the waiter admits on release")
        .expect("admitted after release");

    // Capacity free but a waiter parked over the rate budget: the parked
    // waiter still wins the precedence — Busy, not RateLimited.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_requests_per_minute(1)
            .rate_window(Duration::from_secs(2))
            .build(),
    );
    let _grant = rl.try_acquire().expect("the budget-filling grant");
    let rl2 = rl.clone();
    let waiter = common::spawn_bounded(move || rl2.try_acquire_for(Duration::from_secs(1)));
    wait_for_parked(&rl, 1);
    assert_eq!(
        rl.admission(),
        Admission::Busy,
        "a parked waiter blocks admission even when capacity is free"
    );
    assert!(matches!(
        waiter.join().expect("the bounded acquire ends"),
        Err(AcquireError::TimedOut(_))
    ));
}

#[test]
fn admission_is_rate_limited_with_the_exact_slide_edge() {
    // Real clock: the window slides, so the edge is finite and known.
    // Limit 4, window 500 ms: cost 3 + cost 1 fills it. A cost-1 grant needs
    // one unit to leave: the first grant (weight 3, recorded first) is
    // enough, so the edge is the FIRST grant's slide edge.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_millis(500))
            .build(),
    );
    let a = rl.try_acquire_cost(cost(3)).expect("cost 3 fits");
    let b = rl
        .try_acquire_cost(cost(1))
        .expect("cost 1 fills the window");
    let Admission::RateLimited { retry_after } = rl.admission() else {
        panic!("the budget is full: admission must be RateLimited");
    };
    assert_retry_after_near_window(retry_after, Duration::from_millis(500));
    drop(a);
    drop(b);
    std::thread::sleep(Duration::from_millis(550));
    assert_eq!(
        rl.admission(),
        Admission::Ready,
        "the slid window admits a cost-1 grant again"
    );

    // Precedence: capacity full AND budget full is Busy, not RateLimited —
    // the acquire paths check capacity before the budget.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_requests_per_minute(1)
            .rate_window(Duration::from_millis(500))
            .build(),
    );
    let lease = rl
        .try_acquire()
        .expect("the grant fills capacity and budget");
    assert_eq!(rl.admission(), Admission::Busy, "capacity comes first");
    drop(lease);
    let Admission::RateLimited { retry_after } = rl.admission() else {
        panic!("capacity is free again but the budget is still full");
    };
    assert_retry_after_near_window(retry_after, Duration::from_millis(500));
}

#[test]
fn admission_reports_the_enforced_decision_under_shadow_and_kill_switch() {
    // Shadow over capacity: the probe keeps reporting the enforced decision
    // (Busy), not the shadow admission — the documented exception.
    let shadow = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .mode(Mode::Shadow)
            .build(),
    );
    let _a = shadow.acquire().expect("shadow admits past capacity");
    let _b = shadow.acquire().expect("shadow admits past capacity");
    assert_eq!(
        shadow.admission(),
        Admission::Busy,
        "shadow over capacity still reports the enforced decision"
    );

    // Shadow with nothing blocking the enforced path is Ready.
    let shadow = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .mode(Mode::Shadow)
            .build(),
    );
    assert_eq!(shadow.admission(), Admission::Ready);

    // Shadow with the budget full but capacity free: RateLimited — the
    // enforced decision, again not the shadow admission.
    let shadow = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_requests_per_minute(1)
            .rate_window(Duration::from_secs(2))
            .mode(Mode::Shadow)
            .build(),
    );
    let _grant = shadow.try_acquire().expect("shadow records the token");
    assert!(matches!(
        shadow.admission(),
        Admission::RateLimited { retry_after } if retry_after > Duration::ZERO
    ));

    // The kill switch off does not flip the probe either: the enforced
    // decision is what the probe reports.
    let rl = RateLimiter::new(Config::builder().max_concurrent(1).slot_ttl(TTL).build());
    let _held = rl.try_acquire().expect("the held lease");
    rl.set_enforced(false);
    assert_eq!(
        rl.admission(),
        Admission::Busy,
        "the kill switch does not flip the probe to Ready"
    );
}

#[test]
fn admission_is_busy_when_the_shared_tier_is_class_blocked() {
    // Capacity 10 with class "a" reserving 500‰ (5 slots): fill 4 class-a
    // leases and 5 shared leases. Capacity is free (9 of 10) and the budget
    // is off, but the shared tier is class-blocked — the class rule reads
    // 9 + 1 + 1 unused class reserve = 11 > 10 — so a cost-1 `try_acquire`
    // on the shared tier is refused and the probe must agree: Busy, not
    // Ready (S6/T6).
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .class(ClassSpec {
                name: "a".to_string(),
                reserved_permille: 500,
            })
            .build(),
    );
    let mut class_held = Vec::new();
    for _ in 0..4 {
        class_held.push(rl.try_acquire_class("a").expect("class-a lease"));
    }
    let mut shared_held = Vec::new();
    for _ in 0..5 {
        shared_held.push(rl.try_acquire().expect("shared lease"));
    }

    // The authoritative reservation agrees: the shared tier is refused by
    // the class rule while capacity is still free.
    assert!(
        rl.try_acquire().is_none(),
        "the class rule blocks the shared tier"
    );

    // The probe reports the same enforced decision — and mutates nothing.
    let before = rl.stats();
    for _ in 0..10 {
        assert_eq!(rl.admission(), Admission::Busy);
    }
    assert_eq!(before, rl.stats(), "the probe mutates no counter");

    // The class tier itself is still admissible (its own rule holds), so
    // the Busy answer is specific to the class-blocked shared tier.
    let extra = rl.try_acquire_class("a").expect("the class tier admits");
    drop(extra);
    drop(class_held);
    drop(shared_held);
}

#[test]
fn admission_consumes_nothing() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_requests_per_minute(3)
            .rate_window(Duration::from_secs(2))
            .build(),
    );
    let before = rl.stats();
    for _ in 0..10 {
        assert_eq!(rl.admission(), Admission::Ready);
    }
    let after = rl.stats();
    assert_eq!(before, after, "the probe mutates no counter");
    // The authoritative reservation still works after the probes.
    let slot = rl.try_acquire().expect("try_acquire is unaffected");
    assert_eq!(rl.admission(), Admission::Ready, "one unit is still free");
    drop(slot);
}

// ── S9 R5 bullet: snapshot exactness with mixed costs (limit/window/
// remaining/reset_after, None when the window is empty, None snapshot when
// RPM is off) ──

#[test]
fn the_snapshot_is_none_when_rpm_limiting_is_off() {
    let rl = RateLimiter::new(Config::builder().max_concurrent(4).slot_ttl(TTL).build());
    assert_eq!(rl.rate_limit_snapshot(), None);
}

#[test]
fn the_snapshot_is_exact_with_mixed_costs() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .max_requests_per_minute(9)
            .rate_window(Duration::from_millis(500))
            .build(),
    );
    // Fresh window: the full budget is left and no grant has been recorded,
    // so nothing frees yet — reset_after is None.
    let snap = rl
        .rate_limit_snapshot()
        .expect("RPM limiting is on: the snapshot exists");
    assert_eq!(snap.limit, 9);
    assert_eq!(snap.window, Duration::from_millis(500));
    assert_eq!(snap.remaining, 9);
    assert_eq!(snap.reset_after, None, "the window holds no grant");

    // Mixed costs: 3 + 4 = 7 of 9 used, 2 left; the earliest grant is the
    // first one's slide edge.
    let a = rl.try_acquire_cost(cost(3)).expect("cost 3 fits");
    let b = rl
        .try_acquire_cost(cost(4))
        .expect("cost 4 fits (3+4=7 <= 9)");
    let snap = rl.rate_limit_snapshot().expect("the snapshot exists");
    assert_eq!(snap.limit, 9);
    assert_eq!(snap.window, Duration::from_millis(500));
    assert_eq!(snap.remaining, 2, "mixed costs sum exactly");
    let reset_after = snap.reset_after.expect("the window holds grants");
    assert_retry_after_near_window(reset_after, Duration::from_millis(500));
    drop(a);
    drop(b);

    // The window slides empty: the full budget is back, nothing frees.
    std::thread::sleep(Duration::from_millis(550));
    let snap = rl.rate_limit_snapshot().expect("the snapshot exists");
    assert_eq!(snap.remaining, 9);
    assert_eq!(snap.reset_after, None, "the window holds no grant again");
}

#[test]
fn the_snapshot_tracks_the_window_as_it_slides() {
    // Real clock: reset_after shrinks as the earliest grant ages and turns
    // None once the window holds no grant.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_millis(500))
            .build(),
    );
    let _grant = rl.try_acquire_cost(cost(2)).expect("the grant fits");
    let snap = rl.rate_limit_snapshot().expect("the snapshot exists");
    assert_eq!(snap.remaining, 2);
    let reset_after = snap.reset_after.expect("a grant is inside the window");
    assert_retry_after_near_window(reset_after, Duration::from_millis(500));

    std::thread::sleep(Duration::from_millis(550));
    let snap = rl.rate_limit_snapshot().expect("the snapshot exists");
    assert_eq!(snap.remaining, 4, "the slid window is empty again");
    assert_eq!(snap.reset_after, None);
}

#[test]
fn the_snapshot_reports_the_default_window_and_saturates_remaining() {
    // No rate_window: the documented 60 s default, and the reset edge is
    // never further than the window away.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_requests_per_minute(5)
            .build(),
    );
    let snap = rl.rate_limit_snapshot().expect("the snapshot exists");
    assert_eq!(snap.window, Duration::from_secs(60));
    assert_eq!(snap.remaining, 5);
    assert_eq!(snap.reset_after, None);

    let _grant = rl
        .try_acquire_cost(cost(5))
        .expect("cost 5 fills the budget");
    let snap = rl.rate_limit_snapshot().expect("the snapshot exists");
    assert_eq!(snap.remaining, 0, "the budget is spent exactly");
    let reset_after = snap.reset_after.expect("a grant is inside the window");
    assert!(
        reset_after <= Duration::from_secs(60),
        "the edge is never further than the window ({reset_after:?})"
    );
    assert!(
        reset_after > Duration::from_secs(50),
        "the probe follows the grant immediately ({reset_after:?})"
    );
}
