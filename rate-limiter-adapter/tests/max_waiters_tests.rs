//! R4 bounded waiter queue: `Config.max_waiters` caps how many callers may
//! park; a caller that cannot be admitted immediately and finds the parked
//! queue full is refused at once with `AcquireError::Overloaded`, taking no
//! ticket, no capacity and no rate token.
//!
//! Every assertion goes through the public API (`RateLimiter::acquire`,
//! `try_acquire_for`, `try_acquire`, `stats`) — nothing under `src/` is
//! reached into. "Refused at once" is proven with a bounded worker thread
//! and `recv_timeout`: an implementation that parks the shed caller instead
//! of refusing it fails the receive instead of hanging the suite.
//!
//! Thread usage stays within the shared ceiling: every spawn goes through
//! `common::spawn_bounded` and no test here spawns more than 4 workers.

mod common;

use jai_inference_rate_limiter_adapter::{
    AcquireError, Config, Mode, OverloadKind, OverloadedError, RateLimiter,
};
use std::sync::mpsc;
use std::sync::Arc;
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

// ── The bounded queue sheds instead of growing ──

#[test]
fn bounded_queue_admits_holder_parks_second_and_sheds_the_third() {
    // Capacity 1, wait queue bounded at 1, RPM window wide open so the
    // rate-token assertions isolate the queue bound from budget effects.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(1)
            .max_requests_per_minute(8)
            .rate_window(Duration::from_secs(60))
            .try_build()
            .expect("valid configuration"),
    );

    // The holder is admitted immediately: capacity is free.
    let holder = rl.acquire().expect("the holder is admitted");
    assert_eq!(rl.stats().rpm_used, Some(1), "the holder spends one token");
    assert_eq!(rl.stats().waiting, 0, "the holder never parks");

    // The second caller cannot be admitted and parks (queue now full).
    let rl_w2 = rl.clone();
    let w2 = common::spawn_bounded(move || rl_w2.acquire());
    wait_for_parked(&rl, 1);
    assert_eq!(rl.stats().waiting, 1, "the second waiter parks");

    // The third caller cannot be admitted and finds the queue full: it is
    // refused at once — a parked implementation would never return here,
    // so the bounded receive is what proves "at once".
    let rl_t3 = rl.clone();
    let shed = within(Duration::from_secs(2), move || rl_t3.acquire())
        .expect("the shed caller must be refused immediately, not parked");
    match shed {
        Err(AcquireError::Overloaded(err)) => {
            assert_eq!(err.bound, 1, "the refusal names the configured queue bound");
            assert_eq!(
                err.kind,
                OverloadKind::WaitQueue,
                "the bounded-queue shed identifies as a wait-queue overload"
            );
            assert!(
                !err.to_string().is_empty(),
                "OverloadedError must explain itself to a caller"
            );
        }
        Ok(_) => panic!("a full bounded queue must shed, never admit"),
        Err(other) => panic!("a full bounded queue sheds as Overloaded, got {other:?}"),
    }

    // The shed spent nothing: no rate token, no capacity, no queue entry.
    let s = rl.stats();
    assert_eq!(s.active, 1, "the shed holds no capacity");
    assert_eq!(s.rpm_used, Some(1), "the shed consumed no rate token");
    assert_eq!(s.waiting, 1, "the shed left the queue length unchanged");

    // Releasing the holder admits the parked waiter — the shed caller's
    // ticket was never registered, so the queue holds exactly the waiters
    // it always held.
    drop(holder);
    let admitted = w2.join().expect("W2 thread");
    assert!(
        admitted.is_ok(),
        "the parked waiter admits after the release"
    );
    drop(admitted.ok());
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
    assert_eq!(
        rl.stats().rpm_used,
        Some(2),
        "exactly two tokens: holder + W2"
    );
}

/// The bounded-wait refusal keeps the wait-queue wording and names the
/// `max_waiters` bound: kind, bound and the exact message, through the
/// public constructor (the key-table wording belongs to
/// `OverloadKind::KeyTable`, never to a wait-queue shed).
#[test]
fn wait_queue_overload_keeps_the_wait_queue_wording() {
    let err = OverloadedError::wait_queue_full(4);
    assert_eq!(err.kind, OverloadKind::WaitQueue);
    assert_eq!(err.bound, 4, "the refusal names the configured queue bound");
    assert_eq!(
        err.to_string(),
        "rate limiter overloaded: the wait queue is full (4 waiters parked, \
         max_waiters=4); the request was refused without a ticket, capacity \
         or rate token"
    );
}

#[test]
fn max_waiters_zero_never_parks() {
    // Some(0): a caller that cannot be admitted immediately is refused at
    // once; nobody ever parks, so `waiting` stays 0 throughout.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(0)
            .try_build()
            .expect("valid configuration"),
    );

    let holder = rl.acquire().expect("the holder is admitted");
    assert_eq!(rl.stats().waiting, 0);

    let rl_refused = rl.clone();
    let refused = within(Duration::from_secs(2), move || rl_refused.acquire())
        .expect("max_waiters(0) must refuse immediately, never park");
    assert!(
        matches!(refused, Err(AcquireError::Overloaded(_))),
        "a full (zero-length) queue sheds as Overloaded, got {refused:?}"
    );
    assert_eq!(rl.stats().waiting, 0, "max_waiters(0) never parks");
    assert_eq!(rl.stats().active, 1, "the refusal holds no capacity");

    // Once the holder releases, the next caller is admitted immediately:
    // the zero bound blocks parking, not admission.
    drop(holder);
    let admitted = rl.acquire().expect("admitted once capacity frees");
    assert_eq!(rl.stats().waiting, 0, "an immediate admission never parks");
    drop(admitted);
}

#[test]
fn default_max_waiters_is_unbounded_like_before() {
    // The default (`None`) keeps today's behaviour: the queue never sheds,
    // every waiter parks, and the holder's release admits them in order.
    assert!(
        Config::default().max_waiters.is_none(),
        "the default queue bound is unbounded"
    );
    assert!(
        Config::builder()
            .try_build()
            .expect("valid")
            .max_waiters
            .is_none(),
        "the builder default is unbounded"
    );
    assert_eq!(
        Config::builder()
            .max_waiters(3)
            .try_build()
            .expect("valid")
            .max_waiters,
        Some(3)
    );
    assert_eq!(
        Config::builder()
            .max_waiters(0)
            .try_build()
            .expect("valid")
            .max_waiters,
        Some(0),
        "Some(0) is a valid bound: never park"
    );

    let rl = Arc::new(RateLimiter::new(
        Config::builder().max_concurrent(1).slot_ttl(TTL).build(),
    ));
    const WAITERS: usize = 3;
    let holder = rl.acquire().expect("holder");

    let mut handles = Vec::new();
    for _ in 0..WAITERS {
        let rl_for_thread = Arc::clone(&rl);
        let handle = common::spawn_bounded(move || rl_for_thread.acquire());
        handles.push(handle);
        // Deterministic ticket order: each waiter must be parked before the
        // next is spawned, so an unbounded queue parks all three.
        wait_for_parked(&rl, handles.len());
    }
    assert_eq!(
        rl.stats().waiting,
        WAITERS,
        "the unbounded default parks every waiter, none sheds"
    );

    drop(holder);
    for handle in handles {
        let admitted = handle.join().expect("waiter");
        assert!(admitted.is_ok(), "every unbounded waiter admits");
        drop(admitted.ok());
    }
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
}

// ── A bounded timeout retires cleanly and never admits afterwards ──

#[test]
fn bounded_acquire_timeout_retires_its_ticket_and_admits_nothing_afterwards() {
    // Real clock: the bounded acquire must actually time out.
    //
    // R4 view of the timeout path: the timed-out caller retires its ticket
    // (the queue length returns to what it was), spends no rate token, and
    // is never admitted afterwards — the only later admission belongs to a
    // fresh caller. (The `timed_out_total` counter itself lands with R7.)
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(1)
            .max_requests_per_minute(8)
            .rate_window(Duration::from_secs(60))
            .try_build()
            .expect("valid configuration"),
    );

    let holder = rl.acquire().expect("holder");
    assert_eq!(rl.stats().rpm_used, Some(1));

    // R7: every timeout outcome counts once, from the first attempt.
    assert_eq!(rl.stats().timed_out_total, 0, "the holder never timed out");

    // W1 takes the head ticket and gives up on its deadline.
    let rl_w1 = rl.clone();
    let w1 = within(Duration::from_secs(5), move || {
        rl_w1.try_acquire_for(Duration::from_millis(150))
    })
    .expect("the bounded acquire must finish on its deadline");
    match w1 {
        Err(AcquireError::TimedOut(_)) => {}
        other => panic!("the bounded acquire must time out, got {other:?}"),
    }
    assert_eq!(
        rl.stats().timed_out_total,
        1,
        "R7: the first timed-out acquire counts once"
    );
    assert_eq!(
        rl.stats().waiting,
        0,
        "the timed-out ticket is retired: the queue length returns to zero"
    );
    assert_eq!(
        rl.stats().rpm_used,
        Some(1),
        "the timed-out acquire consumed no rate token"
    );

    // While the holder keeps the slot, the (now free) queue slot admits a
    // fresh parker instead of staying stuck behind the retired ticket.
    // W2's deadline stays far below the holder's `slot_ttl`, so the holder
    // never becomes a zombie and W2 can only ever time out.
    let rl_w2 = rl.clone();
    let w2 = common::spawn_bounded(move || rl_w2.try_acquire_for(Duration::from_millis(500)));
    wait_for_parked(&rl, 1);
    let rl_shed = rl.clone();
    let shed = within(Duration::from_secs(2), move || rl_shed.acquire())
        .expect("the shed must be immediate");
    assert!(
        matches!(shed, Err(AcquireError::Overloaded(_))),
        "the queue is full again with the fresh parker, got {shed:?}"
    );
    // W2 gives up on its own short deadline: it must time out, never be
    // admitted while the holder keeps the slot.
    let w2_result = w2.join().expect("W2 thread");
    assert!(
        matches!(w2_result, Err(AcquireError::TimedOut(_))),
        "the fresh bounded waiter times out, got {w2_result:?}"
    );
    assert_eq!(
        rl.stats().timed_out_total,
        2,
        "R7: the second timed-out acquire counts once too"
    );

    // After the release, exactly one fresh caller is admitted — the
    // timed-out W1 never receives a slot afterwards, and no ghost lease
    // ever appears.
    drop(holder);
    let admitted = rl.acquire().expect("the fresh caller is admitted");
    let s = rl.stats();
    assert_eq!(s.active, 1, "only the fresh caller holds a lease");
    assert_eq!(s.waiting, 0, "no stale ticket survived the timeouts");
    assert_eq!(
        s.admitted_total, 2,
        "R7: the fresh caller is the second admitted grant"
    );
    assert_eq!(
        s.rpm_used,
        Some(2),
        "exactly two tokens: holder + fresh caller; neither timeout nor shed spent one"
    );
    drop(admitted);
}

// ── Degenerate configs keep their old contract under a bounded queue ──

#[test]
fn degenerate_zero_limit_configs_surface_exhausted_even_with_a_bounded_queue() {
    // A zero-limit configuration can never admit a request: it must keep
    // surfacing `Exhausted` — never `Overloaded`, never a hang — whatever
    // the queue bound says. Config literals are the documented interop
    // path that bypasses builder validation, so these are reachable.
    for bound in [Some(0), Some(1), Some(4), None] {
        // Zero concurrency.
        let config = Config {
            max_concurrent: 0,
            slot_ttl: TTL,
            max_requests_per_minute: None,
            rate_window: Duration::from_secs(60),
            max_waiters: bound,
            // Enforced mode: the degenerate contract is an enforced-mode
            // contract — a shadow config would admit instead of exhausting.
            mode: Mode::Enforce,
            enforce_permille: 1000,
            classes: Vec::new(),
            adaptive: None,
        };
        let rl = RateLimiter::new(config);
        assert!(
            rl.try_acquire().is_none(),
            "zero concurrency admits nothing"
        );
        let rl_probe = rl.clone();
        let result = within(Duration::from_secs(2), move || rl_probe.acquire())
            .expect("a degenerate config must not hang");
        assert!(
            matches!(result, Err(AcquireError::Exhausted(_))),
            "zero concurrency surfaces Exhausted (bound {bound:?}), got {result:?}"
        );

        // Zero RPM limit.
        let config = Config {
            max_concurrent: 5,
            slot_ttl: TTL,
            max_requests_per_minute: Some(0),
            rate_window: Duration::from_secs(60),
            max_waiters: bound,
            mode: Mode::Enforce,
            enforce_permille: 1000,
            classes: Vec::new(),
            adaptive: None,
        };
        let rl = RateLimiter::new(config);
        assert!(
            rl.try_acquire().is_none(),
            "a zero RPM limit admits nothing"
        );
        let rl_probe = rl.clone();
        let result = within(Duration::from_secs(2), move || rl_probe.acquire())
            .expect("a degenerate config must not hang");
        assert!(
            matches!(result, Err(AcquireError::Exhausted(_))),
            "zero RPM surfaces Exhausted (bound {bound:?}), got {result:?}"
        );
    }
}
