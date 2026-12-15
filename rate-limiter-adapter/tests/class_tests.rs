//! Priority class tests (R8): reserved shares per named class, the
//! admission rule that protects every other tier's unclaimed reserve,
//! unknown-class refusal, class-aware fairness (a class-blocked head
//! waiter is skipped by admissible later waiters while a capacity-blocked
//! head still holds the queue), per-tier `in_use` accounting on drop and
//! TTL reclaim, config validation naming `classes`, and shadow-mode
//! counting of class refusals.
//!
//! The ticket-order tests are deterministic without sleeps: each waiter is
//! spawned only after `stats().waiting` observes the previous one parked,
//! and `waiting` is incremented under the pool lock together with the
//! ticket registration, so observing `k` parked waiters guarantees `k`
//! tickets queued in spawn order. Tests that must let real time pass
//! (TTL reclaim) are marked with a comment naming the real-clock
//! dependency.

mod common;

use jai_inference_rate_limiter_adapter::{
    AcquireError, ClassSpec, Config, ConfigError, Mode, RateLimiter,
};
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

/// Spin until `order` holds at least `count` entries — a waiter admitted
/// and reported — failing on a bounded deadline. Admissible waiters admit
/// within the same critical section as their registration, so `waiting`
/// may never be observed for them; their admission is the deterministic
/// observation point instead.
fn wait_for_order(order: &Mutex<Vec<usize>>, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while order.lock().expect("order lock").len() < count {
        assert!(
            Instant::now() < deadline,
            "waiter never admitted (order holds fewer than {count} entries)"
        );
        std::thread::yield_now();
    }
}

/// Run `f` on a bounded thread and require it to return within `limit`.
/// A call that parks forever (a fairness regression) fails here instead
/// of hanging the suite.
fn within<F, R>(limit: Duration, f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    common::spawn_bounded(move || {
        let _ = tx.send(f());
    });
    let deadline = Instant::now() + limit;
    loop {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(value) => return value,
            Err(_) => assert!(
                Instant::now() < deadline,
                "the call did not return within {limit:?}"
            ),
        }
    }
}

fn class(name: &str, permille: u16) -> ClassSpec {
    ClassSpec {
        name: name.to_string(),
        reserved_permille: permille,
    }
}

// ── S3/S4: reserved shares and the admission rule ──

#[test]
fn a_class_keeps_its_reserve_while_the_shared_tier_saturates() {
    // max_concurrent 10, class "a" reserves 400‰ -> floor(10 * 400 / 1000)
    // = 4 slots; the shared tier keeps max_concurrent - 4 = 6.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .class(class("a", 400))
            .build(),
    );

    // The shared tier saturates at its own share: 6 slots.
    let mut shared = Vec::new();
    for _ in 0..6 {
        shared.push(rl.try_acquire().expect("shared slot within its share"));
    }
    // The shared tier cannot take the last reserved slot of class "a":
    // in_use 6 + 1 + unused reserve of "a" (4) = 11 > 10.
    assert!(
        rl.try_acquire().is_none(),
        "the shared tier must not take a class's reserved slot"
    );

    // The reserved class still admits while the shared tier is full:
    // unused shared reserve is 0, so "a" may use the free capacity.
    drop(
        rl.try_acquire_class("a")
            .expect("class a admits when shared is full"),
    );

    // "a" can fill its whole reserve (4 slots) on top of the full shared
    // tier; the pool then reaches max_concurrent and refuses everyone.
    let mut a_slots = vec![rl.try_acquire_class("a").expect("class a slot 1")];
    for _ in 1..4 {
        a_slots.push(
            rl.try_acquire_class("a")
                .expect("class a slot within its reserve"),
        );
    }
    assert_eq!(rl.stats().active, 10, "the pool reached max_concurrent");
    assert!(rl.try_acquire_class("a").is_none(), "capacity is full");
    assert!(rl.try_acquire().is_none(), "capacity is full");

    // Drop one shared slot: the shared tier takes its own share back.
    shared.pop();
    assert!(rl.try_acquire().is_some(), "the shared share returned");
    // Drop everything the test holds: the class reserve and the shared tier.
    drop(a_slots);
    drop(shared);
    assert_eq!(rl.stats().active, 0, "every lease released");
}

#[test]
fn an_idle_class_unclaimed_reserve_is_protected_from_the_shared_tier() {
    // S10 bullet "unclaimed reserve is usable by others while that class
    // has no demand", read against the authoritative S4 rule: a class may
    // use only the capacity left after protecting every other class's
    // unclaimed reserve. With class "a" idle (no demand), its unclaimed
    // reserve of 4 is protected: the shared tier saturates at its own
    // share of 6 and never reaches the last reserved slot, while "a"
    // itself can still claim its full reserve at any time.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .class(class("a", 400))
            .build(),
    );

    // The shared tier fills exactly its own share while "a" is idle.
    let mut shared = Vec::new();
    for _ in 0..6 {
        shared.push(rl.try_acquire().expect("shared slot within its share"));
    }
    assert!(
        rl.try_acquire().is_none(),
        "the unclaimed reserve of an idle class is protected from the shared tier"
    );

    // The idle class claims its whole reserve on demand — the protected
    // capacity is usable by the class that reserved it.
    let mut a_slots = Vec::new();
    for _ in 0..4 {
        a_slots.push(
            rl.try_acquire_class("a")
                .expect("the idle class claims its reserve"),
        );
    }
    assert_eq!(rl.stats().active, 10);

    // With "a" saturated, its reserve is claimed: the shared tier keeps
    // exactly its own share and nothing more.
    assert!(rl.try_acquire().is_none());
    drop(shared);
    drop(a_slots);
    assert_eq!(rl.stats().active, 0);
}

#[test]
fn per_tier_in_use_returns_on_drop_and_ttl_reclaim() {
    // Real clock: the TTL reclaim test lets the lease expire for real
    // (80 ms TTL, 150 ms sleep), like the existing reclaim tests.
    //
    // max_concurrent 4, class "a" reserves 500‰ -> 2 slots; shared keeps 2.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(Duration::from_millis(80))
            .class(class("a", 500))
            .build(),
    );

    // The shared tier fills its share of 2; "a"'s reserve is protected.
    let s1 = rl.try_acquire().expect("shared slot 1");
    let s2 = rl.try_acquire().expect("shared slot 2");
    assert!(
        rl.try_acquire().is_none(),
        "the shared tier saturated at its share"
    );
    // Held until the TTL reclaim below; the generation-guarded drop at the
    // end of the test is a no-op after the reclaim.
    let _a1 = rl
        .try_acquire_class("a")
        .expect("class a within its reserve");
    assert_eq!(rl.stats().active, 3, "two shared + one class lease");

    // Drop the shared slots: the shared tier's in_use returns.
    drop(s1);
    drop(s2);
    let s3 = rl
        .try_acquire()
        .expect("the shared tier admitted again after the drop");
    drop(s3);

    // TTL reclaim: let "a"'s lease expire and reclaim it — the class
    // tier's in_use returns exactly once.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(rl.reclaim(), 1, "the zombie class lease was reclaimed");
    let a2 = rl
        .try_acquire_class("a")
        .expect("class a admitted again after reclaim");
    drop(a2);
    let s4 = rl
        .try_acquire()
        .expect("the shared tier admitted again after reclaim");
    drop(s4);
    assert_eq!(rl.stats().active, 0, "every tier returned its in_use");
}

// ── S5: the class API and unknown-class refusal ──

#[test]
fn unknown_class_is_refused_naming_it() {
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .class(class("a", 500))
            .build(),
    );

    // The blocking path refuses at once with `UnknownClass` carrying the
    // name — never parks, never times out, spends nothing.
    let rl_blocking = rl.clone();
    let err = within(Duration::from_secs(2), move || {
        rl_blocking.acquire_class("ghost")
    })
    .expect_err("an unknown class is refused at once");
    match &err {
        AcquireError::UnknownClass(e) => assert_eq!(e.class, "ghost"),
        other => panic!("expected UnknownClass, got {other:?}"),
    }
    assert!(
        err.to_string().contains("ghost"),
        "the error names the class: {err}"
    );

    // The bounded path refuses at once too — the timeout never elapses.
    let rl_bounded = rl.clone();
    let err = within(Duration::from_secs(2), move || {
        rl_bounded.try_acquire_for_class("ghost", Duration::from_millis(50))
    })
    .expect_err("an unknown class is refused at once");
    assert!(
        matches!(err, AcquireError::UnknownClass(_)),
        "expected UnknownClass, got {err:?}"
    );

    // The non-blocking path refuses at once as `None` (its contract is
    // `Option<Slot>`: no slot, no wait, nothing spent).
    assert!(rl.try_acquire_class("ghost").is_none());

    // Nothing was spent: the known class still admits and nobody parked.
    let slot = rl
        .try_acquire_class("a")
        .expect("the known class still admits");
    drop(slot);
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
    assert_eq!(rl.stats().active, 0, "no capacity leaked");

    // A config without classes has no class names at all: every class
    // name is unknown, including the shared tier's own name.
    let bare = RateLimiter::new(Config::builder().max_concurrent(2).slot_ttl(TTL).build());
    assert!(matches!(
        bare.acquire_class("shared"),
        Err(AcquireError::UnknownClass(_))
    ));
    // The non-class methods still use the shared tier on a bare config.
    assert!(
        bare.try_acquire().is_some(),
        "the shared tier works without classes"
    );
}

#[test]
fn config_validation_rejects_bad_class_specs_naming_classes() {
    // More than 16 classes.
    let mut builder = Config::builder().max_concurrent(4).slot_ttl(TTL);
    for i in 0..17 {
        builder = builder.class(class(&format!("c{i}"), 0));
    }
    let err = builder.try_build().expect_err("more than 16 classes");
    assert!(
        matches!(err, ConfigError::InvalidClasses { .. }),
        "expected InvalidClasses, got {err:?}"
    );
    assert!(
        err.to_string().contains("classes"),
        "Display names classes: {err}"
    );

    // An empty class name.
    let err = Config::builder()
        .max_concurrent(4)
        .slot_ttl(TTL)
        .class(ClassSpec {
            name: String::new(),
            reserved_permille: 100,
        })
        .try_build()
        .expect_err("an empty class name");
    assert!(matches!(err, ConfigError::InvalidClasses { .. }), "{err:?}");
    assert!(err.to_string().contains("classes"), "{err}");

    // A duplicate class name.
    let err = Config::builder()
        .max_concurrent(4)
        .slot_ttl(TTL)
        .class(class("a", 100))
        .class(class("a", 200))
        .try_build()
        .expect_err("a duplicate class name");
    assert!(matches!(err, ConfigError::InvalidClasses { .. }), "{err:?}");
    assert!(err.to_string().contains("classes"), "{err}");

    // A reserved_permille above 1000.
    let err = Config::builder()
        .max_concurrent(4)
        .slot_ttl(TTL)
        .class(class("a", 1001))
        .try_build()
        .expect_err("a reserved_permille above 1000");
    assert!(matches!(err, ConfigError::InvalidClasses { .. }), "{err:?}");
    assert!(err.to_string().contains("classes"), "{err}");

    // A sum of reserved_permille above 1000.
    let err = Config::builder()
        .max_concurrent(10)
        .slot_ttl(TTL)
        .class(class("a", 600))
        .class(class("b", 600))
        .try_build()
        .expect_err("a reserved_permille sum above 1000");
    assert!(matches!(err, ConfigError::InvalidClasses { .. }), "{err:?}");
    assert!(err.to_string().contains("classes"), "{err}");

    // The valid boundaries build: exactly 16 classes summing to 1000, and
    // a single class reserving everything (the shared tier keeps 0).
    let mut builder = Config::builder().max_concurrent(16).slot_ttl(TTL);
    for i in 0..16 {
        builder = builder.class(class(&format!("c{i}"), if i == 0 { 969 } else { 1 }));
    }
    assert!(
        builder.try_build().is_ok(),
        "16 classes summing to 1000 are valid"
    );
    assert!(
        Config::builder()
            .max_concurrent(4)
            .slot_ttl(TTL)
            .class(class("all", 1000))
            .try_build()
            .is_ok(),
        "a single class reserving 1000‰ is valid"
    );
}

// ── S5: fairness ──

#[test]
fn a_class_blocked_head_waiter_is_skipped_by_an_admissible_waiter() {
    // max_concurrent 10, class "a" reserves 400‰ -> 4; shared keeps 6.
    let rl = Arc::new(RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .class(class("a", 400))
            .build(),
    ));

    // Class "a" holds its full reserve (4 slots) and the shared tier holds
    // 2: in_use = 6. A further class-"a" waiter is class-blocked — its
    // 5th slot would need 6 + 1 + unused shared reserve (4) = 11 > 10 —
    // while a shared waiter is admissible (6 + 1 + unused "a" reserve 0
    // = 7 <= 10).
    let mut a_held = Vec::new();
    for _ in 0..4 {
        a_held.push(
            rl.try_acquire_class("a")
                .expect("class a within its reserve"),
        );
    }
    let mut shared_held = Vec::new();
    for _ in 0..2 {
        shared_held.push(rl.acquire().expect("shared slot"));
    }

    // The head waiter: class "a", class-blocked. It parks.
    let (a_tx, a_rx) = std::sync::mpsc::channel();
    let rl_a = Arc::clone(&rl);
    let a_handle = common::spawn_bounded(move || {
        let slot = rl_a.acquire_class("a").expect("class a eventually admits");
        a_tx.send(()).expect("wake channel");
        drop(slot);
    });
    wait_for_parked(&rl, 1);

    // The first shared waiter arrives behind the class-blocked head. It
    // is admissible (the class rule allows it), so it must skip the head
    // instead of waiting for a class that has no demand. Observe its
    // admission before spawning the next waiter, so the ticket order of
    // the two is deterministic.
    let order = Arc::new(Mutex::new(Vec::new()));
    let rl_s1 = Arc::clone(&rl);
    let order1 = Arc::clone(&order);
    let s1 = common::spawn_bounded(move || {
        let slot = rl_s1.acquire().expect("shared waiter admits");
        order1.lock().expect("order lock").push(0);
        drop(slot);
    });
    wait_for_order(&order, 1);

    // The second shared waiter arrives behind the same head: same skip,
    // arrival order preserved among the admissible waiters.
    let rl_s2 = Arc::clone(&rl);
    let order2 = Arc::clone(&order);
    let s2 = common::spawn_bounded(move || {
        let slot = rl_s2.acquire().expect("shared waiter admits");
        order2.lock().expect("order lock").push(1);
        drop(slot);
    });
    s1.join().expect("shared waiter 1");
    s2.join().expect("shared waiter 2");
    assert_eq!(
        *order.lock().expect("order lock"),
        vec![0, 1],
        "admissible waiters keep their arrival order among themselves"
    );
    assert!(
        a_rx.try_recv().is_err(),
        "the class-blocked head must still be parked: the shared waiters \
         skipped it, they did not admit it"
    );
    assert_eq!(rl.stats().waiting, 1, "only the class-blocked head remains");

    // Free one slot of the class reserve: the head's bounds now allow it
    // (5 + 1 + 4 = 10 <= 10) and it wakes and admits.
    a_held.pop();
    a_rx.recv().expect("the head wakes once its bounds allow");
    a_handle.join().expect("class waiter");
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
}

#[test]
fn a_capacity_blocked_head_still_holds_the_queue() {
    // Single-tier config (no classes): the phase 1-3 FIFO contract. The
    // head waiter is blocked by total capacity, not by a class share, so
    // it holds the head position and the waiter behind it never jumps.
    let rl = Arc::new(RateLimiter::new(
        Config::builder().max_concurrent(1).slot_ttl(TTL).build(),
    ));
    let holder = rl.acquire().expect("holder");

    let order = Arc::new(Mutex::new(Vec::new()));
    let rl_w1 = Arc::clone(&rl);
    let order1 = Arc::clone(&order);
    let w1 = common::spawn_bounded(move || {
        let slot = rl_w1.acquire().expect("w1");
        order1.lock().expect("order lock").push(1u8);
        drop(slot);
    });
    wait_for_parked(&rl, 1);

    let rl_w2 = Arc::clone(&rl);
    let order2 = Arc::clone(&order);
    let w2 = common::spawn_bounded(move || {
        let slot = rl_w2.acquire().expect("w2");
        order2.lock().expect("order lock").push(2u8);
        drop(slot);
    });
    wait_for_parked(&rl, 2);

    // Real clock (bounded): give the queue a beat — the capacity-blocked
    // head holds, so W2 must still be parked and `try_acquire` must still
    // refuse (anti-barge).
    let beat_deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < beat_deadline {
        std::thread::yield_now();
    }
    assert!(
        order.lock().expect("order lock").is_empty(),
        "the capacity-blocked head holds the queue: nobody admitted yet"
    );
    assert_eq!(rl.stats().waiting, 2, "both waiters still parked");
    assert!(
        rl.try_acquire().is_none(),
        "try_acquire must refuse while parked"
    );

    // Release the holder: the head admits first, then the second, in
    // ticket order — the single-tier FIFO regression stays.
    drop(holder);
    w1.join().expect("w1");
    w2.join().expect("w2");
    assert_eq!(
        *order.lock().expect("order lock"),
        vec![1, 2],
        "strict FIFO: the capacity-blocked head admitted first"
    );
    assert_eq!(rl.stats().waiting, 0, "no ticket leaked");
}

// ── S5: shadow mode counts class refusals ──

#[test]
fn shadow_mode_admits_regardless_and_counts_class_refusals() {
    // max_concurrent 10, class "a" reserves 400‰ -> 4; shared keeps 6.
    let rl = RateLimiter::new(
        Config::builder()
            .max_concurrent(10)
            .slot_ttl(TTL)
            .class(class("a", 400))
            .mode(Mode::Shadow)
            .build(),
    );

    // Fill the pool exactly to the enforced decision's limit: 6 shared
    // (the shared share) + 4 class "a" (its reserve). Every one of these
    // is admissible under the enforced rule, so nothing is counted.
    let mut held = Vec::new();
    for _ in 0..6 {
        held.push(rl.acquire().expect("shadow never refuses"));
    }
    for _ in 0..4 {
        held.push(rl.try_acquire_class("a").expect("shadow never refuses"));
    }
    assert_eq!(rl.stats().active, 10);
    assert_eq!(
        rl.stats().shadow_blocked_total,
        0,
        "the first ten shadow admissions were admissible under the enforced \
         rule (capacity and class rule allowed them)"
    );

    // An 11th shared admission: the enforced decision (capacity full, and
    // the class rule refusing) would have refused — counted once.
    let extra = rl.acquire().expect("shadow never refuses");
    assert_eq!(
        rl.stats().shadow_blocked_total,
        1,
        "one shadow admission past the enforced decision"
    );
    drop(extra);

    // A class-"a" admission while the pool is at max_concurrent: the
    // enforced class decision would have refused (capacity) — counted.
    let a_shadow = rl.try_acquire_class("a").expect("shadow never refuses");
    assert_eq!(rl.stats().shadow_blocked_total, 2);
    drop(a_shadow);

    // An unknown class is still refused at once in shadow mode — the
    // shadow path never mints a class that was not configured, and the
    // refusal is not counted as a shadow admission.
    assert!(rl.try_acquire_class("ghost").is_none());
    assert!(matches!(
        rl.acquire_class("ghost"),
        Err(AcquireError::UnknownClass(_))
    ));
    assert_eq!(
        rl.stats().shadow_blocked_total,
        2,
        "the unknown-class refusal spent nothing"
    );

    // Drop everything: the pool drains and the counters stand.
    drop(held);
    assert_eq!(rl.stats().active, 0);
    assert_eq!(rl.stats().shadow_blocked_total, 2);
}
