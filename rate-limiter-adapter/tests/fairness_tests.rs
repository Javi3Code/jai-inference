//! Fairness tests: strict FIFO admission, anti-barging `try_acquire`,
//! and ticket retirement.
//!
//! The ticket-order tests are deterministic without sleeps: each waiter is
//! spawned only after `stats().waiting` observes the previous one parked,
//! and `waiting` is incremented under the pool lock together with the
//! ticket registration, so observing `k` parked waiters guarantees `k`
//! tickets queued in spawn order. Tests that must let real time pass
//! (rate-window slide, acquisition timeout) are marked with a comment
//! naming the real-clock dependency.

mod common;

use jai_inference_rate_limiter_adapter::{AcquireError, Config, RateLimiter};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);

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

#[test]
fn fifo_waiters_are_admitted_strictly_in_ticket_order() {
    // Capacity 1, no RPM: the holder occupies the only slot, then six
    // waiters park in known ticket order and must be admitted strictly in
    // that order as the holder releases one slot after another.
    let rl = Arc::new(RateLimiter::new(
        Config::builder().max_concurrent(1).slot_ttl(TTL).build(),
    ));
    const WAITERS: usize = 6;
    let order = Arc::new(Mutex::new(Vec::new()));

    let holder = rl.acquire().expect("holder");

    let mut handles = Vec::new();
    for i in 0..WAITERS {
        let rl_for_thread = Arc::clone(&rl);
        let order = Arc::clone(&order);
        let handle = common::spawn_bounded(move || {
            let slot = rl_for_thread.acquire().expect("acquire");
            order.lock().expect("order lock").push(i);
            drop(slot); // frees capacity for the next head waiter
        });
        handles.push(handle);
        // Deterministic ticket order: waiter `i` must be parked (ticket
        // registered) before waiter `i + 1` is spawned.
        wait_for_parked(&rl, i + 1);
    }

    // `try_acquire` must refuse while anyone is parked — it may never
    // take capacity from under a parked waiter.
    assert!(
        rl.try_acquire().is_none(),
        "try_acquire must refuse while waiters are parked"
    );

    // Release the holder: waiters must be admitted strictly in ticket order.
    drop(holder);
    for h in handles {
        h.join().expect("waiter");
    }
    assert_eq!(
        *order.lock().expect("order lock"),
        (0..WAITERS).collect::<Vec<_>>(),
        "admission must follow ticket order, not condvar luck"
    );
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
}

#[test]
fn rate_blocked_head_holds_the_queue_and_try_acquire_refuses() {
    // Real clock: the rate window must slide before the parked waiters
    // can be admitted.
    //
    // Capacity is FREE (0 of 2 in use) yet two waiters are parked because
    // the rate budget is exhausted: the head-of-line rule must keep the
    // rate-blocked first waiter ahead of the capacity-ready second one,
    // and `try_acquire` must refuse instead of barging.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(TTL)
            .max_requests_per_minute(1)
            .rate_window(Duration::from_millis(150))
            .build(),
    );

    // One grant fills the window; dropping it returns capacity but the
    // budget stays exhausted until the window slides.
    let grant = rl.try_acquire().expect("grant fills the window");
    drop(grant);

    let order = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for i in 0..2usize {
        let rl_for_thread = rl.clone();
        let order = Arc::clone(&order);
        let handle = common::spawn_bounded(move || {
            let slot = rl_for_thread.acquire().expect("acquire");
            order.lock().expect("order lock").push(i as u8);
            drop(slot);
        });
        handles.push(handle);
        wait_for_parked(&rl, i + 1);
    }

    // Capacity is free, waiters are parked: `try_acquire` must still
    // refuse ("would block"), never take the slot from under the queue.
    assert!(
        rl.try_acquire().is_none(),
        "try_acquire must refuse while waiters are parked even with free capacity"
    );

    for h in handles {
        h.join().expect("waiter");
    }
    assert_eq!(
        *order.lock().expect("order lock"),
        vec![0, 1],
        "head-of-line: the rate-blocked first waiter is admitted first; the \
         capacity-ready second waiter never jumps the queue"
    );
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
}

#[test]
fn timed_out_waiter_retires_its_ticket_without_stalling_the_queue() {
    // Real clock: the bounded acquire must actually time out.
    //
    // The head waiter gives up on its deadline; its ticket must be retired
    // without leaking or stalling the queue, and the waiters behind it must
    // then be admitted in their own ticket order.
    let rl = Arc::new(RateLimiter::new(
        Config::builder().max_concurrent(1).slot_ttl(TTL).build(),
    ));
    let holder = rl.acquire().expect("holder");

    // W1 takes the head ticket, parks, and gives up on its deadline.
    let rl_w1 = rl.clone();
    let w1 = common::spawn_bounded(move || rl_w1.try_acquire_for(Duration::from_millis(120)));
    wait_for_parked(&rl, 1);
    assert!(
        matches!(w1.join().expect("W1"), Err(AcquireError::TimedOut(_))),
        "the bounded acquire must time out while the holder keeps the slot"
    );

    // W2 and W3 park behind the retired head.
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for i in 2..4usize {
        let rl_for_thread = Arc::clone(&rl);
        let order = Arc::clone(&order);
        let handle = common::spawn_bounded(move || {
            let slot = rl_for_thread.acquire().expect("acquire");
            order.lock().expect("order lock").push(i as u8);
            drop(slot);
        });
        handles.push(handle);
        wait_for_parked(&rl, i - 1);
    }

    drop(holder);
    for h in handles {
        h.join().expect("waiter");
    }
    assert_eq!(
        *order.lock().expect("order lock"),
        vec![2, 3],
        "the waiters behind the retired head are admitted in ticket order"
    );
    assert_eq!(rl.stats().waiting, 0, "the timed-out ticket must not leak");

    // The queue drained: with nobody parked, `try_acquire` works again.
    let slot = rl.try_acquire().expect("queue drained after retirement");
    drop(slot);
}

/// Liveness pin for the targeted wakeups: **no wake can be lost.**
///
/// Property: with capacity 1 and `N` waiters parked in ticket order, a
/// single release must start a chain of admissions in which *every* waiter
/// wakes and admits — each through its own signal — strictly in ticket
/// order, and once the chain completes nothing is parked (`stats().waiting
/// == 0`) and nothing is held (`stats().active == 0`): no waiter is left
/// parked after the queue drains.
///
/// Deterministic by construction, with no sleeps and no wall-clock
/// deadlines: capacity 1 serialises the admissions, each waiter reports its
/// wake through the channel only after it actually admitted, and the main
/// thread observes the wakes in ticket order. A lost wake would stall the
/// chain and the next `recv` would never complete, so the test fails by
/// hanging on a broken liveness property instead of racing a clock.
#[test]
fn sequential_releases_wake_every_waiter_and_the_queue_drains() {
    let rl = Arc::new(RateLimiter::new(
        Config::builder().max_concurrent(1).slot_ttl(TTL).build(),
    ));
    let waiters = common::thread_budget();
    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    let holder = rl.acquire().expect("holder");

    let mut handles = Vec::new();
    for i in 0..waiters {
        let rl_for_thread = Arc::clone(&rl);
        let tx = tx.clone();
        let handle = common::spawn_bounded(move || {
            let slot = rl_for_thread.acquire().expect("acquire");
            // The wake was delivered: this waiter admitted. Report it
            // through the channel, then release the capacity for the next
            // head waiter.
            tx.send(i).expect("wake channel");
            drop(slot);
        });
        handles.push(handle);
        // Deterministic ticket order: waiter `i` must be parked (ticket
        // registered, signal in the queue) before waiter `i + 1` is spawned.
        wait_for_parked(&rl, i + 1);
    }
    drop(tx);

    // Release the holder once: the admission chain must run to completion.
    // Every waiter must wake through its own signal — a lost wake would
    // stall the chain here, with a waiter left parked after the drain.
    drop(holder);
    for expected in 0..waiters {
        // No deadline: the chain is causally ordered (capacity 1 admits one
        // waiter at a time, strictly in ticket order), so each wake is
        // delivered exactly when the previous waiter released. A hang here
        // is a liveness failure, not a flaky timing race.
        let woken = rx.recv().expect("wake delivery");
        assert_eq!(
            woken, expected,
            "waiter {expected} must wake next: admission must follow ticket \
             order, not condvar luck"
        );
    }
    for h in handles {
        h.join().expect("waiter");
    }
    let s = rl.stats();
    assert_eq!(s.waiting, 0, "no waiter left parked after the queue drains");
    assert_eq!(s.active, 0, "every lease released: the queue drained");
}
