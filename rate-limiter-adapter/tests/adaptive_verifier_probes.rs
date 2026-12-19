//! Durable probes from the independent verifier of commit `e1d1882`
//! (finish-pending T7/S7), made permanent in the crate suite.
//!
//! - the S7 saturation regression: a `u64::MAX`-nanos sample must neither
//!   panic nor wrap — phase 4 S7's "(saturating arithmetic)" holds on every
//!   step of the R9 estimator;
//! - the verifier's behavior probes: an independent u128 reference of the S7
//!   formula cross-checked over a long scripted sequence, the
//!   tolerance/min/cadence boundaries, and the S8 class-reserve and shadow
//!   interactions.
//!
//! Everything goes through the public API (`RateLimiter::new`,
//! `observe_latency`, `effective_concurrency`, `try_acquire*`, `stats`,
//! the builder). The 13 adaptive tests in `adaptive_tests.rs` stay
//! untouched.

use jai_inference_rate_limiter_adapter::{AdaptiveSpec, ClassSpec, Config, Mode, RateLimiter};
use std::time::Duration;

const TTL: Duration = Duration::from_secs(30);

fn rl(max: usize, spec: AdaptiveSpec) -> RateLimiter {
    RateLimiter::new(
        Config::builder()
            .max_concurrent(max)
            .slot_ttl(TTL)
            .adaptive(spec)
            .try_build()
            .expect("valid"),
    )
}

// ── Saturation regression (finish-pending T7 / S7) ────────────────────────

#[test]
fn probe_u64_max_sample_does_not_panic_or_wrap() {
    // Two consecutive `u64::MAX` samples (seed + update): the second
    // exercises `short.saturating_mul(3) + n` and
    // `long.saturating_mul(63) + n` on both EWMA lines. A plain `+ n`
    // panics in debug ("attempt to add with overflow"); a wrapping add
    // would silently corrupt the estimator in release.
    let limiter = rl(
        8,
        AdaptiveSpec {
            min_concurrency: 2,
            increase_every: 3,
            queue_tolerance_permille: 100,
        },
    );
    limiter.observe_latency(Duration::from_nanos(u64::MAX));
    limiter.observe_latency(Duration::from_nanos(u64::MAX));
    // Saturated: `short` stays huge and the queuing floor is higher still,
    // so the limit keeps its seeded value.
    assert_eq!(
        limiter.effective_concurrency(),
        8,
        "saturated u64::MAX samples keep the limit at max"
    );

    // Wrap-distinguishing sequence: a small seed, then one `u64::MAX`
    // sample. Saturating arithmetic keeps `short` at u64::MAX (then /4,
    // still far above the queuing floor), so the limit shrinks and floors
    // at min_concurrency; a wrapping add would keep `short` tiny
    // ((3*1000 + u64::MAX) mod 2^64 = 2999, /4 = 749) and miss the shrink
    // entirely, leaving the limit at 8.
    let limiter = rl(
        8,
        AdaptiveSpec {
            min_concurrency: 1,
            increase_every: 3,
            queue_tolerance_permille: 100,
        },
    );
    limiter.observe_latency(Duration::from_nanos(1_000));
    limiter.observe_latency(Duration::from_nanos(u64::MAX));
    assert_eq!(
        limiter.effective_concurrency(),
        1,
        "a saturated EWMA still queues and floors at min_concurrency"
    );
}

// ── Independent verifier behavior probes (read-only verification, now
// durable). Cross-checks the library against an independent u128 reference
// of the S7 formula, plus boundary and interaction cases derived from the
// spec.

/// Independent reference implementation of the S7 algorithm, computed in u128
/// (mathematically exact) and stored with a saturating clamp to u64. Written
/// directly from the S7 text, not copied from src/.
struct Ref {
    limit: usize,
    min_concurrency: usize,
    increase_every: usize,
    tolerance: u128,
    max_concurrent: usize,
    min_rtt: Option<u64>,
    short: u64,
    long: u64,
    since_increase: u64,
}

impl Ref {
    fn new(max: usize, min: usize, inc: usize, tol_permille: u128) -> Self {
        Ref {
            limit: max,
            min_concurrency: min,
            increase_every: inc,
            tolerance: tol_permille,
            max_concurrent: max,
            min_rtt: None,
            short: 0,
            long: 0,
            since_increase: 0,
        }
    }
    fn observe(&mut self, n: u64) {
        let Some(min_rtt) = self.min_rtt else {
            self.min_rtt = Some(n);
            self.short = n;
            self.long = n;
            return;
        };
        let min_rtt = min_rtt.min(n);
        self.min_rtt = Some(min_rtt);
        self.short = (((self.short as u128) * 3 + (n as u128)) / 4).min(u64::MAX as u128) as u64;
        self.long = (((self.long as u128) * 63 + (n as u128)) / 64).min(u64::MAX as u128) as u64;
        let floor = (min_rtt as u128) + (min_rtt as u128) * self.tolerance / 1000;
        if (self.short as u128) > floor {
            let scaled = (self.limit as u128) * (min_rtt as u128) / (self.short as u128);
            let scaled = usize::try_from(scaled).unwrap_or(usize::MAX);
            self.limit = self.min_concurrency.max(self.limit.min(scaled));
            self.since_increase = 0;
        } else {
            self.since_increase = self.since_increase.saturating_add(1);
            if self.since_increase >= self.increase_every as u64 && self.limit < self.max_concurrent
            {
                self.limit += 1;
                self.since_increase = 0;
            }
        }
    }
}

struct Lcg(u64);
impl Lcg {
    fn next_range(&mut self, lo: u64, hi: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        lo + (self.0 >> 33) % (hi - lo)
    }
}

#[test]
fn probe_formula_matches_independent_reference_over_a_sequence() {
    let max = 12;
    let spec = AdaptiveSpec {
        min_concurrency: 3,
        increase_every: 4,
        queue_tolerance_permille: 150,
    };
    let limiter = rl(max, spec.clone());
    let mut reference = Ref::new(max, spec.min_concurrency, spec.increase_every, 150);
    let mut rng = Lcg(0x1234_5678);
    let first = rng.next_range(1_000, 100_000);
    limiter.observe_latency(Duration::from_nanos(first));
    reference.observe(first);
    assert_eq!(limiter.effective_concurrency(), reference.limit, "seed");
    for i in 0..500 {
        let n = rng.next_range(1_000, 100_000_000); // 1us..100ms
        limiter.observe_latency(Duration::from_nanos(n));
        reference.observe(n);
        assert_eq!(
            limiter.effective_concurrency(),
            reference.limit,
            "limit diverged from reference at step {i} after sample {n}ns"
        );
    }
}

#[test]
fn probe_tolerance_zero_queues_on_any_rise() {
    let limiter = rl(
        10,
        AdaptiveSpec {
            min_concurrency: 1,
            increase_every: 5,
            queue_tolerance_permille: 0,
        },
    );
    limiter.observe_latency(Duration::from_nanos(1000));
    assert_eq!(limiter.effective_concurrency(), 10);
    limiter.observe_latency(Duration::from_nanos(2000));
    // short=(3*1000+2000)/4=1250 > 1000+0 -> queuing; limit=min(10,10*1000/1250=8)=8
    assert_eq!(
        limiter.effective_concurrency(),
        8,
        "tolerance 0 queues on a 2x rise"
    );
}

#[test]
fn probe_tolerance_1000_absorbs_a_2_5x_rise() {
    let limiter = rl(
        10,
        AdaptiveSpec {
            min_concurrency: 1,
            increase_every: 5,
            queue_tolerance_permille: 1000,
        },
    );
    limiter.observe_latency(Duration::from_nanos(1000));
    limiter.observe_latency(Duration::from_nanos(2500));
    // short=(3*1000+2500)/4=1375; floor=1000+1000=2000; 1375>2000 false -> no queue
    assert_eq!(
        limiter.effective_concurrency(),
        10,
        "tolerance 1000 absorbs 2.5x"
    );
    limiter.observe_latency(Duration::from_nanos(10000));
    // short=(3*1375+10000)/4=3531 > 2000 -> queuing; limit=min(10,10*1000/3531=2)=2
    assert_eq!(
        limiter.effective_concurrency(),
        2,
        "tolerance 1000 still shrinks on 10x"
    );
}

#[test]
fn probe_min_equals_max_pins_the_limit() {
    let limiter = rl(
        4,
        AdaptiveSpec {
            min_concurrency: 4,
            increase_every: 1,
            queue_tolerance_permille: 100,
        },
    );
    limiter.observe_latency(Duration::from_nanos(100));
    limiter.observe_latency(Duration::from_nanos(100_000_000));
    assert_eq!(
        limiter.effective_concurrency(),
        4,
        "min==max pins the limit"
    );
}

#[test]
fn probe_increase_every_one_climbs_one_per_non_queuing_sample() {
    // Robust cadence probe: after a spike, feed stable samples; once the
    // limit starts climbing it must rise by exactly 1 per sample and never
    // exceed max. The EWMA decay delay is handled by scanning, not assumed.
    let max = 6;
    let limiter = rl(
        max,
        AdaptiveSpec {
            min_concurrency: 2,
            increase_every: 1,
            queue_tolerance_permille: 100,
        },
    );
    limiter.observe_latency(Duration::from_nanos(1000)); // seed, limit 6
    limiter.observe_latency(Duration::from_nanos(100_000)); // spike -> shrink
    let shrunk = limiter.effective_concurrency();
    assert!(shrunk < max, "spike shrank below max, got {shrunk}");
    let mut prev = shrunk;
    let mut climbed = false;
    for _ in 0..200 {
        limiter.observe_latency(Duration::from_nanos(1000));
        let now = limiter.effective_concurrency();
        assert!(
            now >= prev,
            "limit must be non-decreasing under stable samples"
        );
        assert!(now <= max, "limit must never exceed max_concurrent");
        if now > prev {
            assert_eq!(
                now,
                prev + 1,
                "increase_every=1 must climb exactly one slot, {prev}->{now}"
            );
            climbed = true;
        }
        prev = now;
        if climbed && now == max {
            break;
        }
    }
    assert!(
        climbed,
        "the limit must recover under sustained stable samples"
    );
    assert_eq!(prev, max, "sustained stable samples recover to max");
}

#[test]
fn probe_adaptive_limit_binds_over_a_large_class_reserve() {
    // S8: class reserves stay computed from max_concurrent, but capacity
    // admission uses the adaptive limit. Shrink the limit below the class
    // reserve and confirm admissions stop at the adaptive limit.
    let limiter = RateLimiter::new(
        Config::builder()
            .max_concurrent(8)
            .slot_ttl(TTL)
            .class(ClassSpec {
                name: "a".into(),
                reserved_permille: 750,
            }) // reserve 6
            .adaptive(AdaptiveSpec {
                min_concurrency: 1,
                increase_every: 3,
                queue_tolerance_permille: 100,
            })
            .try_build()
            .expect("valid"),
    );
    limiter.observe_latency(Duration::from_micros(100)); // seed
    limiter.observe_latency(Duration::from_millis(10)); // big spike -> floor 1
    assert_eq!(
        limiter.effective_concurrency(),
        1,
        "spike floors the limit at min"
    );
    let held = limiter.try_acquire_class("a").expect("first class lease");
    assert!(
        limiter.try_acquire_class("a").is_none(),
        "adaptive limit binds over the class reserve"
    );
    assert_eq!(limiter.stats().concurrency_limit, 1);
    drop(held);
}

#[test]
fn probe_shadow_uses_adaptive_limit_for_the_enforced_decision() {
    let limiter = RateLimiter::new(
        Config::builder()
            .max_concurrent(8)
            .slot_ttl(TTL)
            .mode(Mode::Shadow)
            .adaptive(AdaptiveSpec {
                min_concurrency: 2,
                increase_every: 3,
                queue_tolerance_permille: 100,
            })
            .try_build()
            .expect("valid"),
    );
    limiter.observe_latency(Duration::from_micros(100));
    limiter.observe_latency(Duration::from_millis(1)); // short=325us -> limit 2
    assert_eq!(limiter.effective_concurrency(), 2);
    let _a = limiter.try_acquire().unwrap();
    let _b = limiter.try_acquire().unwrap();
    let _c = limiter.try_acquire().unwrap(); // 3rd shadow admission past limit 2
    assert_eq!(
        limiter.stats().shadow_blocked_total,
        1,
        "enforced decision counted vs adaptive limit"
    );
    assert_eq!(limiter.stats().active, 3);
}
