//! Tests para el rate limiter core.

mod common;

use jai_inference_rate_limiter_adapter::{Config, RateLimiter};
use std::sync::{Arc, Barrier};
use std::time::Duration;

#[test]
fn basic_acquire_and_drop() {
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_secs(30))
        .build();
    let rl = RateLimiter::new(config);

    let _slot1 = rl.acquire().expect("should acquire first slot");
    let _slot2 = rl.try_acquire().expect("second slot should be available");
    assert!(rl.try_acquire().is_none(), "third should be blocked");

    drop(_slot2);
    assert!(rl.try_acquire().is_some(), "slot freed after drop");
}

#[test]
fn concurrent_acquires() {
    let config = Config::builder()
        .max_concurrent(3)
        .slot_ttl(Duration::from_secs(30))
        .build();
    let rl = Arc::new(RateLimiter::new(config));

    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();

    for i in 0..5 {
        let rl = Arc::clone(&rl);
        let barrier = Arc::clone(&barrier);
        let handle = common::spawn_bounded(move || {
            barrier.wait();
            let slot = rl.acquire().expect("should acquire");
            if i % 2 == 0 {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(slot);
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().expect("thread should not panic");
    }
}

#[test]
fn reclaim_and_reuse() {
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_millis(50))
        .build();
    let rl = RateLimiter::new(config);

    let _s1 = rl.acquire().expect("slot 1");
    let _s2 = rl.acquire().expect("slot 2");
    assert!(rl.try_acquire().is_none());

    std::thread::sleep(Duration::from_millis(100));

    let _ = rl.reclaim();

    assert!(
        rl.try_acquire().is_some(),
        "should have free slots after TTL"
    );
    drop(rl);
}

#[test]
fn concurrent_threads_wait_for_slot() {
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_secs(30))
        .build();
    let rl = Arc::new(RateLimiter::new(config));

    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();

    for _ in 0..3 {
        let rl = Arc::clone(&rl);
        let barrier = Arc::clone(&barrier);
        let handle = common::spawn_bounded(move || {
            barrier.wait();
            let slot = rl.acquire().expect("should acquire");
            drop(slot);
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().expect("thread should not panic");
    }
}

#[test]
fn free_slot_expiry_does_not_grow_pool() {
    let config = Config::builder()
        .max_concurrent(3)
        .slot_ttl(Duration::from_millis(50))
        .build();
    let rl = RateLimiter::new(config);

    // Idle pool: free slots are never zombies, nothing to reclaim
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        rl.reclaim(),
        0,
        "free slots must not be reclaimed as zombies"
    );

    // The pool must still offer exactly max_concurrent slots
    let _a = rl.acquire().expect("slot 1");
    let _b = rl.acquire().expect("slot 2");
    let _c = rl.acquire().expect("slot 3");
    assert!(
        rl.try_acquire().is_none(),
        "pool must never exceed max_concurrent"
    );
}

#[test]
fn reclaim_bounded_and_late_drop_safe() {
    let config = Config::builder()
        .max_concurrent(2)
        .slot_ttl(Duration::from_millis(50))
        .build();
    let rl = RateLimiter::new(config);

    let zombie1 = rl.acquire().expect("slot 1");
    let zombie2 = rl.acquire().expect("slot 2");
    assert!(rl.try_acquire().is_none());

    // Hold past TTL: both become zombies
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(rl.reclaim(), 2, "both held-past-TTL slots are zombies");

    // Capacity is available again, but still bounded to max_concurrent
    let s3 = rl.try_acquire().expect("reclaimed capacity");
    let s4 = rl.try_acquire().expect("second reclaimed capacity");
    assert!(
        rl.try_acquire().is_none(),
        "pool must never exceed max_concurrent"
    );

    // A late drop of an already-reclaimed zombie must not resurrect capacity
    drop(zombie1);
    drop(zombie2);
    assert!(
        rl.try_acquire().is_none(),
        "late zombie drop must not add capacity"
    );

    drop(s4);
    assert!(rl.try_acquire().is_some(), "live slot drop frees capacity");
    drop(s3);
}

#[test]
fn shared_pool_across_clones() {
    let config = Config::builder().max_concurrent(3).build();
    let rl1 = RateLimiter::new(config);
    let rl2 = rl1.clone();

    let _s1 = rl1.acquire().expect("rl1 slot");
    let _s2 = rl2.acquire().expect("rl2 slot");

    // Total pool is shared — 3 slots, 2 taken → 1 free
    let _third = rl1.try_acquire().expect("1 slot still free");
    assert!(
        rl1.try_acquire().is_none(),
        "pool exhausted after 3 acquires"
    );
}
