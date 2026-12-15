//! R6 shadow mode, runtime kill switch, and the enforce fraction.
//!
//! Every assertion goes through the public API (`RateLimiter::acquire`,
//! `try_acquire`, `try_acquire_for`, `set_enforced`, `is_enforced`,
//! `stats`, `Config::builder`) — nothing under `src/` is reached into.
//! "Admitted immediately" is proven with a bounded worker thread and
//! `recv_timeout`: an implementation that parks, sheds or times out an
//! unenforced acquire fails the receive instead of hanging the suite.
//!
//! The sampling tests are deterministic by construction: one caller at a
//! time, and the Ok/Err pattern of a scripted run reveals exactly which
//! admissions the `enforce_permille` sample enforced.

mod common;

use jai_inference_rate_limiter_adapter::{AcquireError, Config, ConfigError, Mode, RateLimiter};
use std::sync::mpsc;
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

// ── Shadow mode always admits, keeps the accounting, saturates available ──

#[test]
fn shadow_mode_admits_beyond_capacity_counts_would_block_and_reclaims() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(2)
            .slot_ttl(Duration::from_millis(20))
            .mode(Mode::Shadow)
            .try_build()
            .expect("a shadow config is valid"),
    );
    // Two leases fill the enforced capacity; neither saw an exhausted
    // budget before its grant, so nothing is counted.
    let _a = rl.acquire().expect("shadow admits the first");
    let _b = rl.acquire().expect("shadow admits the second");
    assert_eq!(rl.stats().active, 2);
    assert_eq!(
        rl.stats().shadow_blocked_total,
        0,
        "capacity was not exhausted before either grant"
    );

    // The third and fourth admissions exceed max_concurrent: admitted
    // anyway — this is the documented shadow exception to
    // `in_use <= max_concurrent`.
    let _c = rl.acquire().expect("shadow never refuses");
    let _d = rl.acquire().expect("shadow never refuses");
    let s = rl.stats();
    assert_eq!(s.active, 4, "shadow leases are tracked like any other");
    assert_eq!(s.available, 0, "available saturates to 0 past the limit");
    assert_eq!(
        s.shadow_blocked_total, 2,
        "one count per admission whose enforced decision would have refused"
    );
    assert_eq!(s.admitted_total, 4, "shadow admissions are grants too");
    assert_eq!(s.waiting, 0, "shadow admissions never park");
    assert_eq!(s.shed_total, 0, "shadow admissions are never shed");

    // The leases are real leases: a drop releases, and TTL reclaim still
    // applies to shadow leases.
    drop(_d);
    assert_eq!(rl.stats().active, 3);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        rl.reclaim(),
        3,
        "TTL reclaim still applies to shadow leases"
    );
    assert_eq!(rl.stats().active, 0);
    assert_eq!(
        rl.stats().shadow_blocked_total,
        2,
        "reclaim never touches the counter"
    );
}

#[test]
fn shadow_mode_counts_would_block_when_the_rpm_budget_is_exhausted() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .max_requests_per_minute(1)
            .rate_window(Duration::from_secs(60))
            .mode(Mode::Shadow)
            .try_build()
            .expect("valid"),
    );
    let _first = rl.acquire().expect("first admission");
    assert_eq!(rl.stats().shadow_blocked_total, 0);
    assert_eq!(rl.stats().rpm_used, Some(1), "the token was recorded");

    // The window is at its limit: the enforced decision would refuse. The
    // shadow admission happens anyway and is counted.
    let _second = rl.acquire().expect("shadow admits anyway");
    assert_eq!(rl.stats().shadow_blocked_total, 1);
    assert_eq!(
        rl.stats().rpm_used,
        Some(1),
        "a full window cannot take a second token"
    );
    assert_eq!(rl.stats().active, 2);
}

#[test]
fn shadow_mode_never_parks_never_sheds_and_never_times_out() {
    // Capacity 1 with a zero-length queue: an enforced caller here is shed
    // with Overloaded; a shadow caller must be admitted immediately.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(0)
            .mode(Mode::Shadow)
            .try_build()
            .expect("valid"),
    );
    let holder = rl.acquire().expect("first admission");

    // Blocking acquire past capacity with a full queue: no park, no shed.
    let admitted = within(Duration::from_secs(2), {
        let rl = rl.clone();
        move || rl.acquire()
    })
    .expect("a shadow acquire must never park");
    assert!(admitted.is_ok(), "shadow never sheds, got {admitted:?}");

    // try_acquire admits without blocking, even past capacity.
    assert!(
        rl.try_acquire().is_some(),
        "try_acquire admits in shadow mode"
    );

    // A bounded acquire whose deadline has already passed still admits:
    // an unenforced decision never times out.
    let bounded = rl
        .try_acquire_for(Duration::ZERO)
        .expect("shadow never times out");

    drop(bounded);
    drop(admitted.unwrap());
    drop(holder);
    let s = rl.stats();
    assert_eq!(s.waiting, 0, "shadow admissions never park");
    assert_eq!(s.shed_total, 0, "shadow admissions are never shed");
    assert_eq!(s.timed_out_total, 0, "shadow admissions never time out");
    assert_eq!(s.shadow_blocked_total, 3, "three admissions past capacity");
}

#[test]
fn shadow_try_acquire_admits_immediately_even_with_a_waiter_parked() {
    // The anti-barge rule protects enforced fairness; with enforcement off
    // there is no fairness left to protect, and every unenforced acquire is
    // admitted immediately (S7). A waiter parked before the kill switch
    // flipped keeps its bounded park and drains with the leases.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_millis(200))
            .try_build()
            .expect("valid"),
    );
    let holder = rl.acquire().expect("enforced admission");
    let rl_bg = rl.clone();
    let waiter = common::spawn_bounded(move || rl_bg.acquire());
    wait_for_parked(&rl, 1);

    rl.set_enforced(false);
    let shadowed = rl
        .try_acquire()
        .expect("shadow try_acquire admits immediately (documented exception)");

    // Release both leases: the freed capacity wakes the parked waiter,
    // which admits and lets the spawned thread finish.
    drop(shadowed);
    drop(holder);
    let result = waiter.join().expect("the parked waiter must finish");
    assert!(
        result.is_ok(),
        "the parked waiter admits once both leases drop, got {result:?}"
    );
}

// ── enforce_permille: exact sampling over a scripted sequence ──

#[test]
fn enforce_permille_1000_enforces_every_admission() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(0)
            .enforce_permille(1000)
            .try_build()
            .expect("1000 is the default and valid"),
    );
    let holder = rl.acquire().expect("the first admission is enforced");
    // p=1000 samples every admission: the second is refused by the bounded
    // queue exactly like the unconfigured default does. The first lease is
    // held, so the enforced path must shed rather than admit.
    let second = within(Duration::from_secs(2), {
        let rl = rl.clone();
        move || rl.acquire()
    })
    .expect("an enforced shed returns at once");
    assert!(
        matches!(second, Err(AcquireError::Overloaded(_))),
        "p=1000 never shadows, got {second:?}"
    );
    assert_eq!(rl.stats().shadow_blocked_total, 0);
    drop(holder);
}

#[test]
fn enforce_permille_0_never_enforces() {
    // Mode stays Enforce: the sample alone decides, and p=0 never
    // enforces, so every acquire takes the shadow path.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(0)
            .enforce_permille(0)
            .try_build()
            .expect("0 is valid"),
    );
    let mut held = Vec::new();
    for _ in 0..3 {
        let admitted = within(Duration::from_secs(2), {
            let rl = rl.clone();
            move || rl.acquire()
        })
        .expect("p=0 never parks");
        assert!(admitted.is_ok(), "p=0 never enforces, got {admitted:?}");
        // Hold the lease: a dropped lease would free the capacity the next
        // iteration's would-block count depends on.
        held.push(admitted.unwrap());
    }
    assert_eq!(rl.stats().shadow_blocked_total, 2);
    assert_eq!(rl.stats().shed_total, 0);
    assert_eq!(rl.stats().timed_out_total, 0);
    assert_eq!(rl.stats().active, 3);
}

#[test]
fn enforce_permille_500_samples_every_other_admission_exactly() {
    // Capacity 1 with a zero-length queue: an enforced admission is refused
    // (Overloaded), an unenforced (shadow) one is admitted. The Ok/Err
    // pattern of the scripted run therefore reveals the sampling exactly.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(0)
            .enforce_permille(500)
            .try_build()
            .expect("valid"),
    );
    let mut pattern = Vec::new();
    let mut held = Vec::new();
    for _ in 0..10 {
        let result = within(Duration::from_secs(2), {
            let rl = rl.clone();
            move || rl.acquire()
        })
        .expect("no caller parks: shadow admits, enforced sheds at once");
        match result {
            // Hold every admitted lease: a dropped lease would free the
            // capacity an enforced admission needs to be refused.
            Ok(slot) => {
                held.push(slot);
                pattern.push('s');
            }
            Err(AcquireError::Overloaded(_)) => pattern.push('e'),
            Err(other) => panic!("unexpected acquire error: {other}"),
        }
    }
    // The sequence counter starts at 0 and the sample is
    // floor((n+1)*p/1000) > floor(n*p/1000): at p=500 the enforced
    // admissions are exactly the odd sequence numbers n=1,3,5,7,9 — every
    // other admission, evenly spread, starting with the first admission
    // unenforced.
    assert_eq!(
        pattern,
        vec!['s', 'e', 's', 'e', 's', 'e', 's', 'e', 's', 'e'],
        "the sampling is exact and evenly spread"
    );
    // The shadow admissions after the first each saw capacity already
    // exhausted; every enforced refusal is a shed.
    assert_eq!(rl.stats().shadow_blocked_total, 4);
    assert_eq!(rl.stats().shed_total, 5);
    assert_eq!(rl.stats().active, 5);
}

// ── Runtime kill switch ──

#[test]
fn the_kill_switch_flips_enforcement_at_runtime() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(1)
            .slot_ttl(TTL)
            .max_waiters(0)
            .try_build()
            .expect("valid"),
    );
    assert!(rl.is_enforced(), "the switch starts on");
    let _holder = rl.acquire().expect("enforced admission");

    // Off: every later acquire takes the shadow path.
    rl.set_enforced(false);
    assert!(!rl.is_enforced(), "is_enforced reflects the switch");
    let shadowed = within(Duration::from_secs(2), {
        let rl = rl.clone();
        move || rl.acquire()
    })
    .expect("shadow never parks");
    assert!(
        shadowed.is_ok(),
        "set_enforced(false) admits past capacity, got {shadowed:?}"
    );
    assert_eq!(rl.stats().shadow_blocked_total, 1);

    // On again: enforcement resumes, subject to mode and sample.
    rl.set_enforced(true);
    assert!(rl.is_enforced());
    let enforced_again = within(Duration::from_secs(2), {
        let rl = rl.clone();
        move || rl.acquire()
    })
    .expect("an enforced shed returns at once");
    assert!(
        matches!(enforced_again, Err(AcquireError::Overloaded(_))),
        "enforcement is restored, got {enforced_again:?}"
    );
    assert_eq!(
        rl.stats().shadow_blocked_total,
        1,
        "the restored acquire was enforced, not shadow"
    );
}

// ── Config validation ──

#[test]
fn out_of_range_permille_is_rejected_naming_the_key() {
    for bad in [1001u16, 1500, u16::MAX] {
        let err = Config::builder()
            .enforce_permille(bad)
            .try_build()
            .expect_err("an out-of-range permille must be rejected");
        assert_eq!(
            err,
            ConfigError::EnforcePermilleOutOfRange { value: bad },
            "the variant names the field: {err:?}"
        );
        let text = err.to_string();
        assert!(
            text.contains("enforce_permille"),
            "Display names the key: {text}"
        );
        assert!(
            text.contains(&bad.to_string()),
            "Display names the value: {text}"
        );
    }
    // The exact message text is pinned: it names the key, the accepted
    // range and the rejected value, with no stray characters.
    let err = Config::builder()
        .enforce_permille(1001)
        .try_build()
        .expect_err("out of range");
    assert_eq!(
        err.to_string(),
        "enforce_permille must be within 0..=1000 (got 1001): the enforce fraction is a permille of admissions — 1000 enforces every admission, 0 never enforces"
    );
    // The boundaries 0 and 1000 are valid.
    for ok in [0u16, 500, 1000] {
        Config::builder()
            .enforce_permille(ok)
            .try_build()
            .expect("the boundary is valid");
    }
}

#[test]
#[should_panic(expected = "enforce_permille")]
fn build_panics_on_an_out_of_range_permille_naming_the_key() {
    Config::builder().enforce_permille(1001).build();
}

#[test]
fn defaults_are_enforce_mode_and_full_permille() {
    let config = Config::builder()
        .try_build()
        .expect("the defaults are valid");
    assert_eq!(config.mode, Mode::Enforce);
    assert_eq!(config.enforce_permille, 1000);
    let rl = RateLimiter::new(config);
    assert!(rl.is_enforced(), "the kill switch starts on");
}
