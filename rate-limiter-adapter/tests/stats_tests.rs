//! R7 extended stats: `admitted_total`, `shed_total`, `timed_out_total`,
//! `wait_nanos_total` and `oldest_wait` are additive `Stats` fields — the
//! existing fields keep their name and meaning. Every assertion goes through
//! the public API (`RateLimiter::acquire`, `try_acquire_for`, `try_acquire`,
//! `stats`) — nothing under `src/` is reached into.
//!
//! The counters are deterministic by construction: the scripted runs below
//! have one caller at a time, or a holder plus exactly one parked waiter, so
//! no concurrent event can race an assertion.

mod common;

use jai_inference_rate_limiter_adapter::{AcquireError, Config, RateLimiter};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);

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

// ── Scripted run: exact counters, all acquire paths ──

#[test]
fn scripted_run_counts_grants_sheds_and_timeouts_exactly() {
    // Capacity 2, bounded queue at 1, RPM window wide open so every
    // assertion isolates the counters from budget effects.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_waiters(1)
            .max_requests_per_minute(8)
            .rate_window(Duration::from_secs(60))
            .try_build()
            .expect("valid configuration"),
    );

    // Fresh stats: every counter starts at zero / None.
    let s = rl.stats();
    assert_eq!(s.admitted_total, 0, "a fresh limiter admits nobody yet");
    assert_eq!(s.shed_total, 0, "a fresh limiter sheds nobody yet");
    assert_eq!(s.timed_out_total, 0, "a fresh limiter times out nobody yet");
    assert_eq!(s.wait_nanos_total, 0, "no parked waiter was ever admitted");
    assert_eq!(
        s.oldest_wait, None,
        "nobody is parked: the head age is None"
    );

    // The holder admits immediately: +1 admitted (an `acquire` grant).
    let holder = rl.acquire().expect("the holder is admitted");
    assert_eq!(rl.stats().admitted_total, 1, "the immediate grant counts");

    // A `try_acquire` grant counts too ("all acquire paths"): capacity is
    // still free, so this path admits without parking.
    let by_try = rl.try_acquire().expect("capacity is free for the probe");
    assert_eq!(
        rl.stats().admitted_total,
        2,
        "a try_acquire grant counts as admitted"
    );
    // Keep `by_try` held so the bounded acquire below must park.

    // The bounded acquire parks and times out: +1 timed_out, admitted
    // unchanged, and the shed path never touches the wait counters.
    let timed_out = rl
        .try_acquire_for(Duration::from_millis(50))
        .expect_err("both slots are held: the bounded acquire must time out");
    assert!(
        matches!(timed_out, AcquireError::TimedOut(_)),
        "the bounded acquire must time out, got {timed_out:?}"
    );
    let s = rl.stats();
    assert_eq!(s.timed_out_total, 1, "the timeout outcome counts once");
    assert_eq!(
        s.admitted_total, 2,
        "a timed-out acquire is not an admission"
    );
    assert_eq!(s.wait_nanos_total, 0, "no waiter was parked and admitted");

    // The bounded acquire parks: it becomes the head parked waiter.
    let rl_park = rl.clone();
    let parker = common::spawn_bounded(move || rl_park.try_acquire_for(Duration::from_secs(5)));
    wait_for_parked(&rl, 1);

    // While the waiter is parked, the queue has a head: its age is observed
    // right now (Some(>0)), not None.
    let oldest = rl.stats().oldest_wait;
    assert!(
        matches!(oldest, Some(age) if age > Duration::ZERO),
        "a parked waiter must have an age greater than zero, got {oldest:?}"
    );
    assert_eq!(
        rl.stats().waiting,
        1,
        "the parked waiter is counted while its age is observed"
    );

    // A second caller that cannot be admitted and finds the queue full is
    // shed at once: +1 shed, admitted unchanged.
    let rl_shed = rl.clone();
    let shed = within(Duration::from_secs(2), move || rl_shed.acquire())
        .expect("the shed caller must be refused immediately, not parked");
    assert!(
        matches!(shed, Err(AcquireError::Overloaded(_))),
        "a full bounded queue sheds as Overloaded, got {shed:?}"
    );
    let s = rl.stats();
    assert_eq!(s.shed_total, 1, "the refused caller counts as shed once");
    assert_eq!(s.admitted_total, 2, "a shed caller is never admitted");

    // Releasing the holder admits the parked waiter: +1 admitted, the
    // parked time is recorded (saturating sum, so strictly > 0), and the
    // queue drains — the head age returns to None.
    drop(holder);
    let admitted = parker.join().expect("the parked waiter thread");
    assert!(
        admitted.is_ok(),
        "the parked waiter admits after the release"
    );
    drop(admitted.ok());
    let s = rl.stats();
    assert_eq!(
        s.admitted_total, 3,
        "the parked admission counts once; the whole run admitted 3 grants"
    );
    assert!(
        s.wait_nanos_total > 0,
        "the parked waiter's wait time is recorded, got {}ns",
        s.wait_nanos_total
    );
    assert_eq!(
        s.oldest_wait, None,
        "the queue drained: the head age is None again"
    );
    assert_eq!(s.shed_total, 1, "the shed counter stays at 1");
    assert_eq!(s.timed_out_total, 1, "the timeout counter stays at 1");
    drop(by_try);
}

// ── oldest_wait tracks the head right now ──

#[test]
fn oldest_wait_is_none_when_empty_and_some_while_a_waiter_is_parked() {
    let rl = Arc::new(RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(1)
            .try_build()
            .expect("valid configuration"),
    ));

    // Nobody parked: None.
    assert_eq!(
        rl.stats().oldest_wait,
        None,
        "an empty queue has no head waiter"
    );

    let holder = rl.acquire().expect("holder");
    let rl_park = rl.clone();
    let parker = common::spawn_bounded(move || rl_park.try_acquire_for(Duration::from_secs(5)));
    wait_for_parked(&rl, 1);

    // One parked waiter: its age is observed now, and it grows with time.
    let first = rl
        .stats()
        .oldest_wait
        .expect("a parked waiter has an observable age");
    assert!(first > Duration::ZERO, "the age must be positive");
    std::thread::sleep(Duration::from_millis(60));
    let second = rl.stats().oldest_wait.expect("the waiter is still parked");
    assert!(
        second > first,
        "the head age grows while the waiter parks ({}ns <= {}ns)",
        first.as_nanos(),
        second.as_nanos()
    );

    drop(holder);
    let admitted = parker.join().expect("the parked waiter thread");
    assert!(
        admitted.is_ok(),
        "the parked waiter admits after the release"
    );
    drop(admitted.ok());

    // The queue drained: None again.
    assert_eq!(
        rl.stats().oldest_wait,
        None,
        "an empty queue has no head waiter"
    );
    assert_eq!(
        rl.stats().admitted_total,
        2,
        "both grants counted: holder + parked admission"
    );
}
