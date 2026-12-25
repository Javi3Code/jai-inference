//! R2 weighted cost: `Config.max_requests_per_minute` is a budget of units
//! per `rate_window`; every grant records `(Instant, weight)` and a grant of
//! cost `c` is admitted only while the summed live weights plus `c` fit the
//! limit. The existing `acquire` / `try_acquire` / `try_acquire_for` are
//! exactly cost 1. A cost larger than the configured limit can never be
//! admitted: with RPM limiting on it is refused at once with
//! `AcquireError::CostTooLarge` (never parked, never timed out, nothing
//! spent); with RPM limiting off any cost is accepted by capacity only.
//!
//! Every assertion goes through the public API (`acquire_cost`,
//! `try_acquire_cost`, `try_acquire_for_cost`, `stats`) — nothing under
//! `src/` is reached into. Window-slide tests use the injectable fake clock
//! (S4/T2) so the timing is deterministic without sleeps; the tests that
//! park a waiter (`timed_out_cost_waiter_spends_nothing`,
//! `big_cost_head_admits_when_its_cost_fits_while_small_follower_waits`)
//! keep the real clock on purpose — a parked waiter wakes on a signal or on
//! its bounded real-time park expiry, never on a clock advance — and name
//! the real-clock dependency with generous margins; the ticket-order tests
//! are deterministic via `stats().waiting` observation, exactly like
//! `fairness_tests.rs`.

mod common;

use jai_inference_rate_limiter_adapter::test_clock::FakeClock;
use jai_inference_rate_limiter_adapter::{AcquireError, Config, Mode, RateLimiter};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);

fn cost(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("test costs are non-zero")
}

/// Spin until `stats().waiting` reaches `target`, failing on a bounded
/// deadline instead of hanging forever.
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

// ── S9 R2 bullet 1: a cost-3 grant with limit 4 admits one such grant and
// refuses the next until the first leaves the window; mixed costs sum
// exactly ──

#[test]
fn weighted_grants_admit_only_while_the_sum_fits_the_limit() {
    // Fake clock (S4/T2): the window slides on a clock advance, no sleep.
    let clock = Arc::new(FakeClock::new());
    let rl = RateLimiter::new_with_clock(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_millis(200))
            .build(),
        clock.clone(),
    );

    let s1 = rl
        .try_acquire_cost(cost(3))
        .expect("cost 3 fits an empty window");
    assert_eq!(rl.stats().rpm_used, Some(3));
    assert_eq!(rl.stats().rpm_remaining, Some(1));
    drop(s1);

    // 3 + 3 = 6 > 4: the next cost-3 grant is refused while the first is live.
    assert!(
        rl.try_acquire_cost(cost(3)).is_none(),
        "a second cost-3 grant must not fit (3+3 > 4)"
    );
    // Mixed costs sum exactly: cost 1 fits the remaining single unit.
    let s2 = rl
        .try_acquire_cost(cost(1))
        .expect("cost 1 fills the window exactly (3+1 = 4)");
    assert_eq!(rl.stats().rpm_used, Some(4));
    assert_eq!(rl.stats().rpm_remaining, Some(0));
    drop(s2);
    assert!(
        rl.try_acquire_cost(cost(1)).is_none(),
        "the window is full: no further grant fits"
    );

    // Once the window slides, a cost-3 grant is admissible again.
    clock.advance(Duration::from_millis(200));
    let s3 = rl
        .try_acquire_cost(cost(3))
        .expect("the slid window admits cost 3 again");
    assert_eq!(rl.stats().rpm_used, Some(3));
    drop(s3);
}

#[test]
fn mixed_costs_sum_exactly_in_stats_and_cost_one_is_the_identity() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .max_requests_per_minute(9)
            .rate_window(Duration::from_secs(60))
            .build(),
    );

    let a = rl.try_acquire_cost(cost(3)).expect("cost 3");
    assert_eq!(
        (
            rl.stats().rpm_used,
            rl.stats().rpm_remaining,
            rl.stats().rpm_limit
        ),
        (Some(3), Some(6), Some(9))
    );
    let b = rl.try_acquire_cost(cost(4)).expect("cost 4");
    assert_eq!(
        (rl.stats().rpm_used, rl.stats().rpm_remaining),
        (Some(7), Some(2))
    );
    // 7 + 3 = 10 > 9: refused, and the refusal spends nothing.
    assert!(rl.try_acquire_cost(cost(3)).is_none());
    assert_eq!(rl.stats().rpm_used, Some(7));
    drop(a);
    drop(b);
    assert_eq!(rl.stats().rpm_used, Some(7), "drops never touch the window");

    // The existing methods are exactly cost 1: three plain grants of a
    // limit-3 window sum to three units, and a fourth is refused.
    let rl1 = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .max_requests_per_minute(3)
            .rate_window(Duration::from_secs(60))
            .build(),
    );
    for _ in 0..3 {
        let s = rl1.try_acquire().expect("cost-1 grant");
        drop(s);
    }
    assert_eq!(rl1.stats().rpm_used, Some(3), "cost 1 sums to the count");
    assert_eq!(rl1.stats().rpm_remaining, Some(0));
    assert!(
        rl1.try_acquire().is_none(),
        "limit 3 is spent by three cost-1 grants"
    );
}

// ── S9 R2 bullet 2: cost > limit is CostTooLarge immediately with nothing
// spent ──

#[test]
fn cost_above_the_limit_is_cost_too_large_with_nothing_spent() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_secs(60))
            .build(),
    );

    let err = rl
        .acquire_cost(cost(5))
        .expect_err("cost 5 can never fit limit 4");
    match &err {
        AcquireError::CostTooLarge(e) => {
            assert_eq!(e.cost, cost(5));
            assert_eq!(e.limit, 4);
            let text = err.to_string();
            assert!(
                text.contains('5') && text.contains('4'),
                "display names the cost and the limit: {text}"
            );
        }
        other => panic!("expected CostTooLarge, got {other:?}"),
    }

    // Nothing spent: no token, no capacity, no ticket, no counters moved.
    let s = rl.stats();
    assert_eq!(s.active, 0, "the refusal holds no capacity");
    assert_eq!(s.rpm_used, Some(0), "the refusal spends no rate token");
    assert_eq!(s.rpm_remaining, Some(4));
    assert_eq!(s.admitted_total, 0);
    assert_eq!(s.shed_total, 0);
    assert_eq!(s.timed_out_total, 0);
    assert_eq!(s.waiting, 0, "the refusal never parks");

    // The bounded path refuses at once too — never parked, never timed out.
    let started = Instant::now();
    let err = rl
        .try_acquire_for_cost(Duration::from_millis(50), cost(5))
        .expect_err("cost 5 can never fit limit 4");
    assert!(
        matches!(err, AcquireError::CostTooLarge(_)),
        "the bounded path refuses with CostTooLarge, not TimedOut: {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the refusal is immediate, not a wait"
    );
    assert_eq!(rl.stats().rpm_used, Some(0), "still nothing spent");

    // The non-blocking path refuses it as `None` (its signature), spending
    // nothing either.
    assert!(rl.try_acquire_cost(cost(5)).is_none());
    assert_eq!(rl.stats().rpm_used, Some(0));

    // A cost that does fit is unaffected by the refusals.
    let slot = rl.try_acquire_cost(cost(4)).expect("cost 4 fits exactly");
    assert_eq!(rl.stats().rpm_used, Some(4));
    drop(slot);
}

// ── S9 R2 bullet 3: cost with RPM off is admitted by capacity only ──

#[test]
fn cost_with_rpm_off_is_admitted_by_capacity_only() {
    let rl = RateLimiter::new(
        Config::builder().max_concurrent(2).slot_ttl(TTL).build(), // no max_requests_per_minute: RPM limiting off
    );

    let huge = NonZeroU32::MAX;
    let a = rl
        .try_acquire_cost(huge)
        .expect("RPM off: any cost is admitted");
    let b = rl
        .try_acquire_cost(huge)
        .expect("capacity 2 admits a second slot");
    assert_eq!(rl.stats().rpm_used, None);
    assert_eq!(rl.stats().rpm_remaining, None);
    assert!(
        rl.try_acquire_cost(huge).is_none(),
        "capacity still gates: both slots are taken"
    );
    drop(a);
    let c = rl.acquire_cost(huge).expect("freed capacity admits again");
    assert_eq!(rl.stats().active, 2);
    drop(b);
    drop(c);
}

// ── S9 R2 bullet 4: a timed-out cost waiter spends nothing ──

#[test]
fn timed_out_cost_waiter_spends_nothing() {
    // Real clock: the bounded acquire must actually time out.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_requests_per_minute(10)
            .rate_window(Duration::from_secs(60))
            .build(),
    );
    let holder = rl.acquire().expect("holder");

    let started = Instant::now();
    let err = rl
        .try_acquire_for_cost(Duration::from_millis(120), cost(2))
        .expect_err("capacity 1 is held: the cost waiter must time out");
    assert!(matches!(err, AcquireError::TimedOut(_)));
    assert!(started.elapsed() >= Duration::from_millis(100));

    let s = rl.stats();
    assert_eq!(s.active, 1, "the timed-out waiter holds no capacity");
    assert_eq!(s.rpm_used, Some(1), "the timed-out waiter spent no token");
    assert_eq!(s.waiting, 0, "the timed-out ticket is retired");
    assert_eq!(s.timed_out_total, 1);

    drop(holder);
    let slot = rl
        .try_acquire_for_cost(Duration::from_secs(1), cost(2))
        .expect("released capacity and budget admit the cost waiter");
    assert_eq!(rl.stats().rpm_used, Some(3), "the admitted waiter spends 2");
    drop(slot);
}

// ── S5 / S9 bullet 5: FIFO with costs — a big-cost head waiter admits once
// its cost fits while a small-cost waiter behind waits its turn ──

#[test]
fn big_cost_head_admits_when_its_cost_fits_while_small_follower_waits() {
    // Real clock: two grants with staggered expiry times slide the window
    // in two steps, so the head (cost 3) fits at the first edge while the
    // follower (cost 1) still does not.
    //
    // Limit 5, window 400 ms: X (cost 3) and Y (cost 2) fill the window.
    // Both are dropped — capacity is free, the budget stays exhausted.
    // At X.at + 400 ms X leaves: budget 3 → the head (cost 3) admits and
    // the follower (cost 1) does not fit (budget 0 left) and holds the head
    // position behind it. At Y.at + 400 ms Y leaves: the follower admits.
    let rl = Arc::new(RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_requests_per_minute(5)
            .rate_window(Duration::from_millis(400))
            .build(),
    ));

    let x = rl.try_acquire_cost(cost(3)).expect("X fills 3 units");
    std::thread::sleep(Duration::from_millis(150));
    let y = rl
        .try_acquire_cost(cost(2))
        .expect("Y fills the window to 5");
    drop(x);
    drop(y);
    assert_eq!(rl.stats().rpm_used, Some(5), "the window is full");

    let admissions = Arc::new(Mutex::new(Vec::<(u8, Instant)>::new()));
    let rl_head = Arc::clone(&rl);
    let admissions_head = Arc::clone(&admissions);
    let head = common::spawn_bounded(move || {
        let slot = rl_head
            .acquire_cost(cost(3))
            .expect("head admits when its cost fits");
        admissions_head
            .lock()
            .expect("admissions")
            .push((0, Instant::now()));
        drop(slot);
    });
    wait_for_parked(&rl, 1);
    let rl_follow = Arc::clone(&rl);
    let admissions_follow = Arc::clone(&admissions);
    let follower = common::spawn_bounded(move || {
        let slot = rl_follow
            .acquire()
            .expect("follower admits at the second edge");
        admissions_follow
            .lock()
            .expect("admissions")
            .push((1, Instant::now()));
        drop(slot);
    });
    wait_for_parked(&rl, 2);

    // Nobody barges while the queue is parked.
    assert!(rl.try_acquire().is_none());

    // First slide edge (X leaves): the head admits, the follower stays
    // parked — the budget freed by X fits exactly the head's cost 3.
    let deadline = Instant::now() + Duration::from_secs(5);
    while rl.stats().waiting != 1 {
        assert!(
            Instant::now() < deadline,
            "the head never admitted (waiting={})",
            rl.stats().waiting
        );
        std::thread::yield_now();
    }
    let s = rl.stats();
    assert_eq!(
        s.rpm_used,
        Some(5),
        "Y is still inside the window plus the head's cost 3"
    );
    assert_eq!(s.rpm_remaining, Some(0), "no budget left for the follower");

    // Second slide edge (Y leaves): the follower admits behind the head.
    head.join().expect("head");
    follower.join().expect("follower");
    let seen = admissions.lock().expect("admissions");
    assert_eq!(
        seen.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 1],
        "the head admitted first; the follower never jumped the queue"
    );
    assert!(
        seen[1].1 >= seen[0].1,
        "the follower admits at or after the head"
    );
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
}

// ── Shadow mode with costs: a shadow admission records the weighted token
// while the window has room for the cost; a cost above the limit is refused
// even in shadow (it can never be admitted) ──

#[test]
fn shadow_admissions_follow_the_weighted_rule() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_secs(60))
            .mode(Mode::Shadow)
            .try_build()
            .expect("valid"),
    );

    // The cost-1 shadow rule is unchanged: a roomy window records the token.
    let _first = rl.acquire_cost(cost(3)).expect("shadow admits");
    assert_eq!(
        rl.stats().rpm_used,
        Some(3),
        "the weighted token was recorded"
    );
    assert_eq!(rl.stats().shadow_blocked_total, 0);

    // 3 + 2 = 5 > 4: no room for cost 2 — the shadow admission happens
    // anyway (never parks/sheds/times out) but records nothing and counts
    // the would-block, exactly like the cost-1 rule.
    let _second = rl.acquire_cost(cost(2)).expect("shadow admits anyway");
    assert_eq!(
        rl.stats().rpm_used,
        Some(3),
        "a window without room records nothing"
    );
    assert_eq!(rl.stats().shadow_blocked_total, 1);

    // Cost 1 still fits the single remaining unit and is recorded.
    let _third = rl.acquire_cost(cost(1)).expect("shadow admits");
    assert_eq!(rl.stats().rpm_used, Some(4));
    assert_eq!(rl.stats().shadow_blocked_total, 1);

    // A cost above the limit can never be admitted: refused at once even
    // in shadow mode, with nothing spent.
    let rl2 = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .max_requests_per_minute(4)
            .rate_window(Duration::from_secs(60))
            .mode(Mode::Shadow)
            .try_build()
            .expect("valid"),
    );
    assert!(matches!(
        rl2.acquire_cost(cost(5)),
        Err(AcquireError::CostTooLarge(_))
    ));
    assert_eq!(rl2.stats().active, 0);
    assert_eq!(rl2.stats().admitted_total, 0);
    assert_eq!(rl2.stats().rpm_used, Some(0));
}
