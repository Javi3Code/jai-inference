//! Concurrency benchmarks for the rate limiter.
//!
//! Operating constraints (same rules are documented in the crate README,
//! section "Thread budget and benchmarks"):
//!
//! - Every thread spawn in this file goes through `common::spawn_bounded`,
//!   which refuses to exceed the per-test thread budget (default 32,
//!   override `JAI_RL_TEST_MAX_THREADS`, hard ceiling 64). Unbounded
//!   fan-out kernel-panicked this host twice, with 7,824 and 9,003 threads
//!   observed in this benchmark binary.
//! - Tests marked `#[ignore]` are timing/throughput exercises and never
//!   run in a routine `cargo test`; each names its exact opt-in invocation
//!   and thread budget in its doc comment.
//! - Performance numbers are printed, not asserted, except where an
//!   existing assertion is a generous order-of-magnitude bound (noted
//!   inline where kept). Correctness assertions (all acquires succeed,
//!   strict ticket order, exact op counts) stay strict and do not depend
//!   on timing.
//!
//! Run the correctness set single-threaded:
//! `cargo test --test benchmarks -- --test-threads=1`
//! Run the opt-in timings:
//! `cargo test --test benchmarks -- --include-ignored --test-threads=1`
//!
//! Dimensions this host cannot measure safely: the 1000-thread fan-out and
//! the 10,000-waiter deep queue that this file used to spawn are NOT run
//! here anymore — that is precisely what panicked the host. The deep-queue
//! property is still measured at the bounded thread-budget dimension;
//! extrapolating the result to 1,000 (or 10,000) waiters is not a
//! measurement on this host and is not claimed.

mod common;

use common::{spawn_bounded, thread_budget};
use jai_inference_rate_limiter_adapter::{Config, RateLimiter};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_MAX_CONCURRENT: usize = 5;
const DEFAULT_SLOT_TTL: Duration = Duration::from_secs(10);

fn make_config(max: usize) -> Config {
    Config::builder()
        .max_concurrent(max)
        .slot_ttl(DEFAULT_SLOT_TTL)
        .build()
}

// ── Functional: concurrency actually works under contention ──

#[test]
fn benchmark_bounded_fanout_all_succeed() {
    // Historically this scenario ran at 100 threads, with a 1000-thread
    // sibling. The 1000-thread dimension cannot be measured safely on this
    // host (see module docs: kernel panics at ~7,800–9,000 threads), so
    // the property — every thread under heavy contention eventually gets
    // its slot, none errors — is measured at the thread-budget dimension
    // instead. Elapsed time is printed, not asserted.
    let threads = thread_budget();
    let config = make_config(DEFAULT_MAX_CONCURRENT);
    let rl = Arc::new(RateLimiter::new(config));
    let barrier = Arc::new(Barrier::new(threads));
    let success = Arc::new(AtomicUsize::new(0));
    let errors = Arc::new(AtomicUsize::new(0));

    let start = Instant::now();

    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let rl = Arc::clone(&rl);
            let barrier = Arc::clone(&barrier);
            let success = Arc::clone(&success);
            let errors = Arc::clone(&errors);
            spawn_bounded(move || {
                barrier.wait();
                let slot = rl.acquire();
                if slot.is_ok() {
                    success.fetch_add(1, Ordering::Relaxed);
                    if i % 3 == 0 {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    drop(slot.ok());
                } else {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    let elapsed = start.elapsed();
    println!(
        "{threads} threads (thread budget): {} succeeded, {} errors, {}ms",
        success.load(Ordering::Relaxed),
        errors.load(Ordering::Relaxed),
        elapsed.as_millis()
    );

    assert_eq!(
        success.load(Ordering::Relaxed),
        threads,
        "all threads should succeed"
    );
    assert_eq!(errors.load(Ordering::Relaxed), 0, "no errors expected");
}

#[test]
fn benchmark_shared_pool_20_clones() {
    let config = make_config(DEFAULT_MAX_CONCURRENT);
    let rl = RateLimiter::new(config);
    const CLONES_MAX: usize = 20;
    const OPS_PER_CLONE: usize = 10;
    // Scenario shape stays 20 clones under the default budget; a lowered
    // override scales the fan-out down instead of failing the guard.
    let clones_n = thread_budget().min(CLONES_MAX);
    let clones: Vec<_> = (0..clones_n).map(|_| rl.clone()).collect();
    let barrier = Arc::new(Barrier::new(clones_n));
    let success = Arc::new(AtomicUsize::new(0));

    let start = Instant::now();

    let handles: Vec<_> = clones
        .into_iter()
        .map(|rl| {
            let barrier = Arc::clone(&barrier);
            let success = Arc::clone(&success);
            spawn_bounded(move || {
                barrier.wait();
                for _ in 0..OPS_PER_CLONE {
                    let slot = rl.acquire().expect("acquire");
                    success.fetch_add(1, Ordering::Relaxed);
                    drop(slot);
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    let elapsed = start.elapsed();
    println!(
        "{clones_n} clones x {OPS_PER_CLONE} ops: {} ops, {}ms",
        success.load(Ordering::Relaxed),
        elapsed.as_millis()
    );

    assert_eq!(
        success.load(Ordering::Relaxed),
        clones_n * OPS_PER_CLONE,
        "every clone op must succeed"
    );
}

// ── Deep-queue benchmark: the cost of admissions in a deep queue ──

#[test]
#[ignore = "timing exercise: opt in with \
           `cargo test --test benchmarks benchmark_deep_queue_admissions_are_linear -- --include-ignored --test-threads=1`"]
fn benchmark_deep_queue_admissions_are_linear() {
    // Synthetic deep queue: capacity 1, one holder, then one waiter per
    // thread parked behind it. The holder releases and each admitted waiter
    // takes the slot for a beat and drops it, so every waiter is admitted
    // strictly in ticket order and the whole chain must complete in time
    // linear in the queue length. A wake scheme that cannot target a waiter
    // (one shared condvar plus wake forwarding) makes each admission cost
    // O(queue) hops and this test degrades from milliseconds to tens of
    // seconds.
    //
    // Measured dimension: the thread budget (default 32 waiters). The
    // original 10,000-waiter dimension is NOT run on this host: spawning
    // that many threads from this binary kernel-panicked the host twice.
    // Extrapolating the 32-waiter result to 1,000 or 10,000 waiters is not
    // a measurement here and is not claimed. At 32 waiters the wall-clock
    // bound below no longer discriminates wake schemes (even an O(n^2)
    // forwarding scheme finishes in milliseconds); the strict ticket-order
    // assertion is what remains load-bearing at this dimension.
    // Real clock: admission order and elapsed time are measured, not slept.
    let waiters = thread_budget();
    // Long TTL: the holder's lease must not expire while the queue is
    // built, or reclaim would start admitting during the build-up phase
    // and confound the measurement.
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_secs(300))
        .build();
    let rl = Arc::new(RateLimiter::new(config));
    let holder = rl.acquire().expect("holder");

    let order = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::with_capacity(waiters);
    for i in 0..waiters {
        let rl_for_thread = Arc::clone(&rl);
        let order = Arc::clone(&order);
        let handle = spawn_bounded(move || {
            let slot = rl_for_thread.acquire().expect("deep-queue acquire");
            order.lock().expect("order lock").push(i);
            drop(slot); // frees capacity for the next head waiter
        });
        handles.push(handle);
        // Deterministic ticket order: waiter `i` must be parked (ticket
        // registered) before waiter `i + 1` is spawned, so spawn order,
        // ticket order and the expected admission order all coincide.
        let park_deadline = Instant::now() + Duration::from_secs(10);
        while rl.stats().waiting <= i {
            assert!(
                Instant::now() < park_deadline,
                "waiter {i} never parked (waiting={} <= {i})",
                rl.stats().waiting
            );
            std::thread::yield_now();
        }
    }

    drop(holder);
    // Admission phase only: queue build-up (thread spawns + parking) is
    // not part of the wake-scheme cost being measured.
    let start = Instant::now();
    for h in handles {
        h.join().expect("deep-queue waiter");
    }
    let elapsed = start.elapsed();

    assert_eq!(
        *order.lock().expect("order lock"),
        (0..waiters).collect::<Vec<_>>(),
        "deep queue must admit strictly in ticket order"
    );
    println!(
        "deep queue of {waiters} waiters (thread budget): admitted in {:.3}s",
        elapsed.as_secs_f64()
    );
    // Kept as a generous order-of-magnitude bound: at the bounded dimension
    // it is far above the observed targeted-wakeup time, so it cannot fail
    // from load; it no longer discriminates wake schemes (see doc comment).
    assert!(
        elapsed < Duration::from_secs(1),
        "deep-queue admissions must stay linear; took {:.3}s",
        elapsed.as_secs_f64()
    );
}

// ── Throughput benchmark (opt-in timing exercise) ──

#[test]
#[ignore = "timing exercise: opt in with \
           `cargo test --test benchmarks benchmark_throughput_50_ops_per_thread -- --include-ignored --test-threads=1`"]
fn benchmark_throughput_50_ops_per_thread() {
    // 5 threads x 50 ops against max_concurrent=3, thread budget 32 (5
    // threads used). Throughput is printed, not asserted; the op count is
    // strict correctness and the 1 s bound is a kept generous
    // order-of-magnitude bound (250 ops of near-zero work).
    const THREADS_MAX: usize = 5;
    const OPS_PER_THREAD: usize = 50;
    let threads_n = thread_budget().min(THREADS_MAX);
    let config = make_config(3);
    let rl = Arc::new(RateLimiter::new(config));
    let barrier = Arc::new(Barrier::new(threads_n));
    let ops = Arc::new(AtomicUsize::new(0));

    let start = Instant::now();

    let handles: Vec<_> = (0..threads_n)
        .map(|_| {
            let rl = Arc::clone(&rl);
            let barrier = Arc::clone(&barrier);
            let ops = Arc::clone(&ops);
            spawn_bounded(move || {
                barrier.wait();
                for _ in 0..OPS_PER_THREAD {
                    let slot = rl.acquire().expect("acquire");
                    ops.fetch_add(1, Ordering::Relaxed);
                    drop(slot);
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    let elapsed = start.elapsed();
    let ops = ops.load(Ordering::Relaxed);
    println!(
        "{threads_n} threads x {OPS_PER_THREAD} ops = {ops} ops in {}ms ({:.0} ops/s)",
        elapsed.as_millis(),
        ops as f64 / elapsed.as_secs_f64()
    );

    assert_eq!(ops, threads_n * OPS_PER_THREAD, "every op must succeed");
    // Kept as a generous order-of-magnitude bound (the original assertion).
    assert!(
        elapsed < Duration::from_millis(1000),
        "should complete in under 1s"
    );
}

// ── TTL benchmarks: reclaim does not block ──

#[test]
fn benchmark_reclaim_reclaims_held_past_ttl_zombies() {
    // Exercises the real TTL path: slots held past `slot_ttl` (never dropped
    // in time) become zombies and reclaim must free their capacity. The old
    // version dropped its slots before sleeping, so it proved nothing about
    // reclamation. Real clock: the zombie path needs time to pass the TTL.
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_millis(50))
        .build();
    let rl = RateLimiter::new(config);

    let z1 = rl.acquire().expect("slot 1");
    let z2 = rl.acquire().expect("slot 2");
    std::thread::sleep(Duration::from_millis(120));

    assert_eq!(rl.reclaim(), 2, "held-past-TTL slots are zombies");

    // Reclaimed capacity is reusable and stays bounded.
    let a = rl.try_acquire().expect("reclaimed capacity");
    let b = rl.try_acquire().expect("second reclaimed capacity");
    assert!(rl.try_acquire().is_none(), "capacity stays bounded at max");
    drop(a);
    drop(b);

    // Late drops of the reclaimed zombies are no-ops (generation guard).
    drop(z1);
    drop(z2);
    assert!(
        rl.try_acquire().is_some(),
        "pool still offers capacity after late drops"
    );
}

#[test]
fn benchmark_reclaim_under_pressure_is_a_cheap_noop() {
    // Behavioural property instead of a wall-clock threshold (the old
    // `< 10 ms` assertion was flaky on CI): after 100 acquire/drop cycles
    // there are no zombies, reclaim finds nothing, and the pool still
    // offers its full capacity.
    let config = Config::builder()
        .max_concurrent(100)
        .slot_ttl(Duration::from_secs(7))
        .build();
    let rl = RateLimiter::new(config);

    let slots: Vec<_> = (0..100).map(|_| rl.acquire().unwrap()).collect();
    drop(slots);

    let reclaimed = rl.reclaim();
    println!(
        "Reclaim after 100 acquire/drop cycles: {} zombies",
        reclaimed
    );
    assert_eq!(reclaimed, 0, "dropped leases are not zombies");

    for _ in 0..100 {
        let slot = rl.try_acquire().expect("pool still offers full capacity");
        drop(slot);
    }
}

#[test]
fn benchmark_ttl_short_does_not_cause_starvation() {
    let config = Config::builder()
        .max_concurrent(3)
        .slot_ttl(Duration::from_secs(7)) // user-requested max
        .build();
    let rl = Arc::new(RateLimiter::new(config));

    // Rapid fire: acquire and drop in a tight loop from multiple threads.
    // Throughput (ops/s) is printed, not asserted; the strict assertion is
    // that acquires succeed at all (no starvation).
    const THREADS_MAX: usize = 10;
    const TRIES_PER_THREAD: usize = 100;
    let threads_n = thread_budget().min(THREADS_MAX);
    let barrier = Arc::new(Barrier::new(threads_n));
    let ops = Arc::new(AtomicUsize::new(0));

    let start = Instant::now();

    let handles: Vec<_> = (0..threads_n)
        .map(|_| {
            let rl = Arc::clone(&rl);
            let barrier = Arc::clone(&barrier);
            let ops = Arc::clone(&ops);
            spawn_bounded(move || {
                barrier.wait();
                for _ in 0..TRIES_PER_THREAD {
                    if let Some(slot) = rl.try_acquire() {
                        ops.fetch_add(1, Ordering::Relaxed);
                        drop(slot);
                    }
                    // Yield to let others try
                    std::thread::yield_now();
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }

    let elapsed = start.elapsed();
    let ops = ops.load(Ordering::Relaxed);
    println!(
        "{threads_n} threads x {TRIES_PER_THREAD} tries: {} successful in {}ms ({:.0} ops/s)",
        ops,
        elapsed.as_millis(),
        ops as f64 / elapsed.as_secs_f64()
    );

    assert!(ops > 0, "should have at least some successful acquires");
    // With TTL of 7s and reclaim every 3s, no starvation should occur
}
