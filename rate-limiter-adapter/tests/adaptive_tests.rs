//! R9 sample-driven adaptive concurrency limit (phase 4 S6-S8, S10).
//!
//! Every assertion goes through the public API (`RateLimiter::new`,
//! `observe_latency`, `effective_concurrency`, `try_acquire`, `acquire`,
//! `stats`, the builder) — nothing under `src/` is reached into. The
//! sample-driven algorithm is deterministic by construction (no wall
//! clock): the scripted runs below feed exact latency samples and assert
//! the exact `limit` sequence the S7 formula produces.
//!
//! Arithmetic reference for the scripted runs (S7), with the default
//! tolerance of 100 permille (10%):
//!
//! - first sample seeds `short`, `long` and `min_rtt`; the limit stays;
//! - then `min_rtt = min(min_rtt, n)`, `short = (3*short + n) / 4`,
//!   `long = (63*long + n) / 64`;
//! - `queuing = short > min_rtt + min_rtt * tolerance / 1000`;
//! - queuing: `limit = max(min_concurrency, min(limit, limit * min_rtt /
//!   short))`, `since_increase = 0`;
//! - otherwise `since_increase += 1`, and at `since_increase >=
//!   increase_every` with `limit < max_concurrent`: `limit += 1`,
//!   `since_increase = 0`.

mod common;

use jai_inference_rate_limiter_adapter::{
    AdaptiveSpec, Builder, Config, ConfigError, Mode, RateLimiter,
};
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

/// The reference adaptive spec used by most scripted runs: floor 2,
/// recovery every 3 non-queuing samples, 10% queue tolerance.
fn spec() -> AdaptiveSpec {
    AdaptiveSpec {
        min_concurrency: 2,
        increase_every: 3,
        queue_tolerance_permille: 100,
    }
}

fn adaptive_rl(max_concurrent: usize, spec: AdaptiveSpec) -> RateLimiter {
    RateLimiter::new(
        Config::builder()
            .max_concurrent(max_concurrent)
            .slot_ttl(TTL)
            .adaptive(spec)
            .try_build()
            .expect("valid adaptive configuration"),
    )
}

fn plain_rl(max_concurrent: usize) -> RateLimiter {
    RateLimiter::new(
        Config::builder()
            .max_concurrent(max_concurrent)
            .slot_ttl(TTL)
            .try_build()
            .expect("valid configuration"),
    )
}

// ── S10: exact `limit` sequence for a scripted sample set ──

#[test]
fn stable_low_latency_samples_keep_the_limit_at_max() {
    let rl = adaptive_rl(8, spec());
    assert_eq!(
        rl.effective_concurrency(),
        8,
        "a fresh adaptive limiter starts at max_concurrent"
    );

    // The first sample seeds the estimators and keeps the limit.
    rl.observe_latency(Duration::from_micros(100));
    assert_eq!(
        rl.effective_concurrency(),
        8,
        "the seeding sample keeps the limit"
    );

    // Stable low-latency samples: `short` stays at/below the threshold
    // (100µs + 10% = 110µs), so nothing ever queues and the limit stays.
    for _ in 0..10 {
        rl.observe_latency(Duration::from_micros(100));
        assert_eq!(
            rl.effective_concurrency(),
            8,
            "stable latency keeps the limit at max"
        );
    }
    assert_eq!(
        rl.stats().concurrency_limit,
        8,
        "stats report the same effective limit"
    );
}

#[test]
fn a_latency_spike_shrinks_the_limit_per_the_formula_and_floors_at_min() {
    let rl = adaptive_rl(8, spec());
    rl.observe_latency(Duration::from_micros(100)); // seed: short = min_rtt = 100µs

    // Spike to 150µs: short = (3*100µs + 150µs)/4 = 112.5µs > 110µs
    // threshold -> queuing. limit = max(2, min(8, 8*100µs/112.5µs)) = 7.
    rl.observe_latency(Duration::from_micros(150));
    assert_eq!(
        rl.effective_concurrency(),
        7,
        "the spike shrinks the limit per limit*min_rtt/short = 7"
    );

    // Spike to 10ms: short = (3*112.5µs + 10ms)/4 = 2.584375ms ->
    // queuing. limit = max(2, min(7, 7*100µs/2.584375ms = 0)) floors at
    // min_concurrency.
    rl.observe_latency(Duration::from_millis(10));
    assert_eq!(
        rl.effective_concurrency(),
        2,
        "the shrink formula floors at min_concurrency"
    );

    // The floor holds: an even bigger spike cannot go below min.
    rl.observe_latency(Duration::from_secs(1));
    assert_eq!(
        rl.effective_concurrency(),
        2,
        "min_concurrency is a hard floor"
    );
}

#[test]
fn a_lower_sample_lowers_min_rtt_and_rescales_the_limit() {
    let rl = adaptive_rl(8, spec());
    rl.observe_latency(Duration::from_micros(200)); // seed: min_rtt = short = 200µs

    // A sample below min_rtt lowers the floor: min_rtt = 50µs,
    // short = (3*200µs + 50µs)/4 = 162.5µs, threshold = 50µs + 5µs =
    // 55µs -> queuing. limit = max(2, min(8, 8*50µs/162.5µs = 2)) = 2.
    rl.observe_latency(Duration::from_micros(50));
    assert_eq!(
        rl.effective_concurrency(),
        2,
        "the lowered min_rtt rescales the limit per the formula"
    );
}

#[test]
fn recovery_adds_one_per_increase_every_non_queuing_samples_up_to_max() {
    let rl = adaptive_rl(8, spec());
    rl.observe_latency(Duration::from_micros(100)); // seed
    rl.observe_latency(Duration::from_micros(150)); // spike: short = 112.5µs, limit 7

    assert_eq!(
        rl.effective_concurrency(),
        7,
        "the spike shrank the limit to 7"
    );

    // The first two non-queuing samples only move the recovery counter
    // (since_increase 1, 2 < increase_every): the limit stays at 7.
    for _ in 0..2 {
        rl.observe_latency(Duration::from_micros(100));
        assert_eq!(
            rl.effective_concurrency(),
            7,
            "fewer than increase_every non-queuing samples have not recovered"
        );
    }
    // The third: since_increase reaches increase_every (3) and the limit
    // climbs by exactly 1.
    rl.observe_latency(Duration::from_micros(100));
    assert_eq!(
        rl.effective_concurrency(),
        8,
        "the third non-queuing sample recovers one slot (increase_every = 3)"
    );

    // At max the recovery stops: further non-queuing samples change
    // nothing.
    for _ in 0..5 {
        rl.observe_latency(Duration::from_micros(100));
        assert_eq!(
            rl.effective_concurrency(),
            8,
            "the limit never exceeds max_concurrent"
        );
    }

    // A new spike shrinks again and resets the recovery counter.
    rl.observe_latency(Duration::from_micros(10_000));
    let shrunk = rl.effective_concurrency();
    assert!(
        shrunk < 8,
        "the spike shrinks the limit again, got {shrunk}"
    );
}

// ── S10: with limit shrunk, admissions park at `in_use == limit` ──

#[test]
fn admissions_park_at_the_shrunk_limit() {
    // Spike to 700µs: short = (3*100µs + 700µs)/4 = 250µs -> queuing.
    // limit = max(2, min(8, 8*100µs/250µs = 3)) = 3.
    let rl = adaptive_rl(8, spec());
    rl.observe_latency(Duration::from_micros(100));
    rl.observe_latency(Duration::from_micros(700));
    assert_eq!(rl.effective_concurrency(), 3, "the limit shrank to 3");

    // The shrunk limit admits exactly `limit` leases, not max_concurrent.
    let mut held: Vec<_> = (0..3)
        .map(|_| rl.try_acquire().expect("slot within the shrunk limit"))
        .collect();
    assert_eq!(held.len(), 3);
    assert!(
        rl.try_acquire().is_none(),
        "in_use == limit: the next try_acquire refuses (would park)"
    );

    let s = rl.stats();
    assert_eq!(s.concurrency_limit, 3, "stats report the effective limit");
    assert_eq!(s.available, 0, "available saturates at the shrunk limit");
    assert_eq!(s.active, 3);

    // A blocking acquire parks at `in_use == limit` and admits only when
    // a lease returns.
    let rl_park = rl.clone();
    let parker = common::spawn_bounded(move || rl_park.acquire());
    wait_for_parked(&rl, 1);
    assert_eq!(
        rl.stats().waiting,
        1,
        "the caller parks at the shrunk limit"
    );

    drop(held.pop());
    let joined = parker.join().expect("the parked waiter thread");
    let admitted_slot = joined.expect("the parked waiter admits after the release");
    assert_eq!(rl.stats().active, 3, "the pool stands at the shrunk limit");
    assert!(rl.try_acquire().is_none(), "still at in_use == limit");
    drop(admitted_slot);
    assert_eq!(rl.stats().active, 2, "the admitted lease returned");
    drop(held);
}

// ── S10: `concurrency_limit` / `available` report the effective limit ──

#[test]
fn stats_report_the_effective_limit_and_saturating_available() {
    let rl = adaptive_rl(8, spec());
    let s = rl.stats();
    assert_eq!(
        s.concurrency_limit, 8,
        "a fresh limiter's effective limit is max_concurrent"
    );
    assert_eq!(s.available, 8, "available starts at the effective limit");
    assert_eq!(
        s.max_concurrent, 8,
        "the configured limit is still reported"
    );

    rl.observe_latency(Duration::from_micros(100));
    rl.observe_latency(Duration::from_micros(700)); // limit -> 3
    let _held = rl.try_acquire().expect("slot 1");
    let _held = rl.try_acquire().expect("slot 2");
    let s = rl.stats();
    assert_eq!(
        s.concurrency_limit, 3,
        "the effective limit follows the samples"
    );
    assert_eq!(s.available, 1, "available = limit - active (saturating)");
    assert_eq!(
        s.max_concurrent, 8,
        "max_concurrent stays the configured one"
    );
}

#[test]
fn adaptive_off_reports_max_concurrent_as_the_effective_limit() {
    let rl = plain_rl(8);
    let s = rl.stats();
    assert_eq!(
        s.concurrency_limit, 8,
        "adaptive off: the effective limit is max_concurrent"
    );
    assert_eq!(s.available, 8);
    assert_eq!(rl.effective_concurrency(), 8);
}

// ── S10: adaptive off leaves everything identical to phase 3 ──

#[test]
fn adaptive_off_makes_observe_latency_a_cheap_no_op() {
    let rl = plain_rl(4);
    // Huge latency samples on a limiter without adaptive configuration
    // change nothing: the limit, the stats and the admission behaviour
    // stay exactly as in phase 3.
    for _ in 0..5 {
        rl.observe_latency(Duration::from_secs(10));
    }
    assert_eq!(rl.effective_concurrency(), 4, "the limit is untouched");
    let s = rl.stats();
    assert_eq!(s.concurrency_limit, 4);
    assert_eq!(s.available, 4);

    // The admission sequence is identical to a phase-3 run: `max` slots,
    // then refusal.
    let held: Vec<_> = (0..4)
        .map(|_| rl.try_acquire().expect("phase-3 capacity"))
        .collect();
    assert!(
        rl.try_acquire().is_none(),
        "capacity stays bounded at max_concurrent"
    );
    drop(held);
}

#[test]
fn adaptive_on_without_samples_admits_exactly_like_phase_3() {
    // Adaptive configured but no sample ever observed: the limit stays at
    // max_concurrent, so behaviour is identical to adaptive off.
    let rl = adaptive_rl(4, spec());
    let held: Vec<_> = (0..4)
        .map(|_| rl.try_acquire().expect("capacity at max_concurrent"))
        .collect();
    assert!(rl.try_acquire().is_none());
    assert_eq!(rl.effective_concurrency(), 4);
    drop(held);
}

// ── Shadow behaviour with the adaptive limit ──

#[test]
fn shadow_admits_past_the_shrunk_limit_and_counts_would_refuse() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(8)
            .slot_ttl(TTL)
            .mode(Mode::Shadow)
            .adaptive(spec())
            .try_build()
            .expect("valid configuration"),
    );
    // Spike to 1ms: short = 325µs -> limit = max(2, min(8, 8*100µs/325µs
    // = 2)) = 2.
    rl.observe_latency(Duration::from_micros(100));
    rl.observe_latency(Duration::from_millis(1));
    assert_eq!(rl.effective_concurrency(), 2);

    // Shadow mode never refuses: all three admissions go through, past
    // the shrunk limit — the documented exception to the capacity
    // invariant.
    let held: Vec<_> = (0..3)
        .map(|_| rl.try_acquire().expect("shadow never refuses"))
        .collect();
    assert_eq!(held.len(), 3, "shadow admissions exceed the limit");

    // The enforced decision (capacity at the shrunk limit) would have
    // refused only the third admission: in_use was 2 >= limit 2 before
    // it.
    let s = rl.stats();
    assert_eq!(s.shadow_blocked_total, 1, "one would-be refusal is counted");
    assert_eq!(s.concurrency_limit, 2);
    assert_eq!(s.available, 0, "available saturates past the limit");
    assert_eq!(s.active, 3);
    drop(held);
}

// ── Recovery signals parked waiters (no lost wake) ──

#[test]
fn a_limit_recovery_wakes_a_parked_waiter() {
    // increase_every = 2 for a quicker recovery.
    let rl = adaptive_rl(
        8,
        AdaptiveSpec {
            min_concurrency: 2,
            increase_every: 2,
            queue_tolerance_permille: 100,
        },
    );
    // Spike to 1ms: short = 325µs -> limit 2 (the floor).
    rl.observe_latency(Duration::from_micros(100));
    rl.observe_latency(Duration::from_millis(1));
    assert_eq!(rl.effective_concurrency(), 2);

    let holder = rl.try_acquire().expect("slot 1");
    let _holder = rl.try_acquire().expect("slot 2");
    assert!(rl.try_acquire().is_none(), "in_use == limit: refuses");

    // A blocking caller parks at the shrunk limit.
    let rl_park = rl.clone();
    let (tx, rx) = mpsc::channel();
    let _handle = common::spawn_bounded(move || {
        let _ = tx.send(rl_park.acquire());
    });
    wait_for_parked(&rl, 1);

    // Non-queuing 100µs samples decay `short` below the threshold and
    // then recover the limit one step at a time; the step that raises
    // the limit must signal the parked waiter.
    let mut recovered = false;
    for _ in 0..50 {
        rl.observe_latency(Duration::from_micros(100));
        if rl.effective_concurrency() > 2 {
            recovered = true;
            break;
        }
    }
    assert!(recovered, "the limit recovers from the non-queuing samples");

    // The wake must have been delivered: the parked caller returns
    // through its channel (bounded, so a lost wake fails here instead of
    // stalling the suite).
    let admitted = within(Duration::from_secs(5), move || rx.recv())
        .expect("the recovered limit admits the parked waiter (a lost wake would stall here)");
    assert!(
        admitted.is_ok(),
        "the parked waiter admits, got {admitted:?}"
    );
    drop(admitted.ok());
    drop(holder);
    let _ = _holder;
}

// ── S8 invariant: the limit never exceeds max_concurrent ──

#[test]
fn the_adaptive_limit_never_exceeds_max_concurrent_under_the_runtime_setter() {
    let rl = adaptive_rl(8, spec());
    rl.observe_latency(Duration::from_micros(100));
    rl.observe_latency(Duration::from_micros(150)); // limit 7
    assert_eq!(rl.effective_concurrency(), 7);

    // Lowering the effective max clamps the adaptive limit: it can never
    // exceed max_concurrent.
    rl.set_max_concurrent(5).expect("valid setter value");
    assert_eq!(
        rl.effective_concurrency(),
        5,
        "the limit clamps to the new max"
    );
    assert_eq!(rl.stats().concurrency_limit, 5);
    let held: Vec<_> = (0..5)
        .map(|_| rl.try_acquire().expect("slots up to the clamped limit"))
        .collect();
    assert!(
        rl.try_acquire().is_none(),
        "admissions stop at the clamped limit"
    );
    drop(held);

    // The setter still validates: zero changes nothing.
    assert!(matches!(
        rl.set_max_concurrent(0),
        Err(ConfigError::ZeroMaxConcurrent)
    ));
    assert_eq!(
        rl.effective_concurrency(),
        5,
        "the rejected setter changed nothing"
    );
}

// ── S13: the runtime setter keeps the adaptive limit inside
//    [min(min_concurrency, max_concurrent), max_concurrent] ──

#[test]
fn lowering_max_concurrent_below_the_adaptive_floor_keeps_the_limit_inside_the_new_bounds() {
    let rl = adaptive_rl(8, spec());
    rl.observe_latency(Duration::from_micros(100)); // seed
    rl.observe_latency(Duration::from_millis(1)); // limit -> 2 (the floor)
    assert_eq!(
        rl.effective_concurrency(),
        2,
        "the spike shrank the limit to the floor"
    );

    // Lowering below min_concurrency: the floor clamps to the new max, so
    // the reported limit is the new max (1) — never below it.
    rl.set_max_concurrent(1).expect("1 is a valid limit");
    assert_eq!(
        rl.effective_concurrency(),
        1,
        "below the floor the limit reports the new max (the floor never exceeds the new max)"
    );
    assert_eq!(rl.stats().concurrency_limit, 1);
    assert_eq!(rl.stats().max_concurrent, 1);

    // Admission is intact at the clamped limit: exactly one lease fits,
    // the next refuses, and in_use never exceeds the new max_concurrent.
    let held = rl
        .try_acquire()
        .expect("the clamped limit admits one lease");
    assert!(
        rl.try_acquire().is_none(),
        "in_use == limit: the next try_acquire refuses"
    );
    let s = rl.stats();
    assert_eq!(s.active, 1);
    assert!(
        s.active <= s.max_concurrent,
        "in_use <= max_concurrent holds after the lowering"
    );
    drop(held);

    // Raising back: the limit stays inside [min_concurrency, new max] —
    // the floor is restored, never left below it.
    rl.set_max_concurrent(8).expect("8 is a valid limit");
    let limit = rl.effective_concurrency();
    assert_eq!(limit, 2, "raising the max back restores the adaptive floor");
    assert!(
        (2..=8).contains(&limit),
        "the limit stays inside [min_concurrency, max_concurrent], got {limit}"
    );
    assert_eq!(rl.stats().concurrency_limit, 2);

    // Admission at the restored limit: two leases fit, the third refuses.
    let held: Vec<_> = (0..2)
        .map(|_| rl.try_acquire().expect("slots up to the restored limit"))
        .collect();
    assert_eq!(held.len(), 2);
    assert!(
        rl.try_acquire().is_none(),
        "admissions stop at the restored limit"
    );
    drop(held);
}

// ── S10: config validation errors naming `adaptive` ──

fn expect_invalid_adaptive(builder: Builder, why: &str) {
    let err = builder
        .try_build()
        .expect_err(&format!("an invalid adaptive spec must be rejected: {why}"));
    assert!(
        matches!(err, ConfigError::InvalidAdaptive { .. }),
        "the rejection must be InvalidAdaptive, got {err:?}"
    );
    let text = err.to_string();
    assert!(
        text.contains("adaptive"),
        "the error message must name `adaptive`, got {text:?}"
    );
}

#[test]
fn config_validation_rejects_invalid_adaptive_naming_adaptive() {
    let base = Config::builder().max_concurrent(4).slot_ttl(TTL);

    // min_concurrency 0.
    expect_invalid_adaptive(
        base.clone().adaptive(AdaptiveSpec {
            min_concurrency: 0,
            increase_every: 1,
            queue_tolerance_permille: 100,
        }),
        "min_concurrency 0",
    );

    // min_concurrency above max_concurrent.
    expect_invalid_adaptive(
        base.clone().adaptive(AdaptiveSpec {
            min_concurrency: 5,
            increase_every: 1,
            queue_tolerance_permille: 100,
        }),
        "min_concurrency above max_concurrent",
    );

    // increase_every 0.
    expect_invalid_adaptive(
        base.clone().adaptive(AdaptiveSpec {
            min_concurrency: 1,
            increase_every: 0,
            queue_tolerance_permille: 100,
        }),
        "increase_every 0",
    );

    // queue_tolerance_permille above 1000.
    expect_invalid_adaptive(
        base.clone().adaptive(AdaptiveSpec {
            min_concurrency: 1,
            increase_every: 1,
            queue_tolerance_permille: 1001,
        }),
        "queue_tolerance_permille above 1000",
    );

    // Boundaries that ARE valid: min_concurrency == max_concurrent and
    // tolerance == 1000 build.
    let ok = base
        .clone()
        .adaptive(AdaptiveSpec {
            min_concurrency: 4,
            increase_every: 1,
            queue_tolerance_permille: 1000,
        })
        .try_build();
    assert!(ok.is_ok(), "the boundary spec is valid: {ok:?}");

    // The default config has adaptive off.
    let default = Config::builder().try_build().expect("valid default");
    assert!(default.adaptive.is_none(), "adaptive defaults to None");
}
