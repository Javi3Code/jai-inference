//! Keyed rate limiter tests (R1, S7): behavior-level, through the public
//! API only. Covers independent per-key budgets and concurrency, the bounded
//! key table (`len() <= max_keys` under a burst), lazy idle eviction (LRU,
//! never a live key), the all-live refusal (`Overloaded`, nothing
//! allocated), `evict_idle` sweeping exactly the keys idle beyond
//! `idle_ttl`, `stats` ownership (`None` for unknown/evicted keys, fresh
//! limiter after eviction), and `try_new` validation naming the rejected
//! field.

mod common;

use jai_inference_rate_limiter_adapter::{
    AcquireError, Config, ConfigError, KeyedOptions, KeyedRateLimiter, OverloadKind, Slot,
};
use std::time::Duration;

/// A permissive base config: the keyed tests exercise the key table, not
/// the pool, so capacity is generous unless a test narrows it on purpose.
fn base_config() -> Config {
    Config::builder()
        .max_concurrent(64)
        .slot_ttl(Duration::from_secs(30))
        .try_build()
        .expect("valid base configuration")
}

fn keyed(max_keys: usize, idle_ttl: Duration) -> KeyedRateLimiter {
    KeyedRateLimiter::try_new(base_config(), KeyedOptions { max_keys, idle_ttl })
        .expect("valid keyed options")
}

fn keyed_with(config: Config, max_keys: usize, idle_ttl: Duration) -> KeyedRateLimiter {
    KeyedRateLimiter::try_new(config, KeyedOptions { max_keys, idle_ttl })
        .expect("valid keyed options")
}

/// R1/S7: two keys with the same config have independent budgets and
/// concurrency — exhausting one leaves the other admissible.
#[test]
fn independent_budgets_and_concurrency_per_key() {
    // Concurrency: key "a" holds the only slot; key "b" is still admitted.
    let config = Config::builder()
        .max_concurrent(1)
        .slot_ttl(Duration::from_secs(30))
        .try_build()
        .expect("valid configuration");
    let kl = keyed_with(config, 4, Duration::from_secs(60));

    let a = kl.acquire("a").expect("a gets the only slot");
    assert_eq!(kl.stats("a").expect("a is known").active, 1);

    // "b" has its own pool: the slot "a" holds is invisible to it.
    let b = kl
        .try_acquire("b")
        .expect("b is independent of a's capacity");
    assert_eq!(kl.stats("b").expect("b is known").active, 1);
    drop(b);

    // A bounded acquire on a third key also proceeds immediately.
    let c = kl
        .try_acquire_for("c", Duration::from_millis(100))
        .expect("c is independent of a's capacity");
    drop(c);
    drop(a);

    // Rate budget: "a" spends the whole 1-unit window; "b" starts fresh.
    let config = Config::builder()
        .max_concurrent(4)
        .max_requests_per_minute(1)
        .rate_window(Duration::from_secs(60))
        .slot_ttl(Duration::from_secs(30))
        .try_build()
        .expect("valid configuration");
    let kl = keyed_with(config, 4, Duration::from_secs(60));

    let a = kl.acquire("a").expect("a spends the budget");
    let stats_a = kl.stats("a").expect("a is known");
    assert_eq!(stats_a.rpm_used, Some(1), "a spent its one unit");
    assert_eq!(stats_a.rpm_remaining, Some(0), "a's budget is exhausted");

    // "b" has its own window: it is admitted while "a" is rate-limited.
    let b = kl.try_acquire("b").expect("b's window is fresh");
    assert_eq!(kl.stats("b").expect("b is known").rpm_used, Some(1));
    drop(b);

    // "a" itself is now refused: its budget is gone.
    assert!(
        kl.try_acquire("a").is_none(),
        "a's exhausted budget refuses further grants"
    );
    drop(a);
}

/// R1/S7: `max_keys` is never exceeded under a burst of distinct keys —
/// insert + eviction keeps `len() <= max_keys`, and once every entry is
/// live the surplus keys are refused with `Overloaded`.
#[test]
fn len_never_exceeds_max_keys_under_burst() {
    const MAX_KEYS: usize = 4;
    let kl = keyed(MAX_KEYS, Duration::from_secs(60));

    let mut held: Vec<Slot> = Vec::new();
    let mut refused = 0;
    for i in 0..10 {
        let key = format!("k{i}");
        match kl.acquire(&key) {
            Ok(slot) => held.push(slot),
            Err(AcquireError::Overloaded(_)) => refused += 1,
            Err(other) => panic!("a full live table refuses as Overloaded, got {other:?}"),
        }
        // The bound holds after every single access, not just at the end.
        assert!(
            kl.len() <= MAX_KEYS,
            "len() {} exceeded max_keys {MAX_KEYS} after accessing {key}",
            kl.len()
        );
    }

    // The first MAX_KEYS keys were inserted; every later key found the
    // table full of recently touched (live) entries and was refused.
    assert_eq!(held.len(), MAX_KEYS, "the first four keys were admitted");
    assert_eq!(refused, 10 - MAX_KEYS, "the surplus keys were refused");
    assert_eq!(kl.len(), MAX_KEYS, "the table sits exactly at max_keys");
}

/// R1/S7: an idle key is evicted for a new key (least recently used first),
/// and the evicted key's later access starts from a fresh limiter — the
/// budget does not survive eviction.
#[test]
fn idle_key_evicted_for_new_key_and_later_access_starts_fresh() {
    let kl = keyed(2, Duration::from_millis(80));

    // "a" builds a history (two grants), then goes idle; "b" is newer.
    let a1 = kl.acquire("a").expect("a first grant");
    drop(a1);
    let a2 = kl.acquire("a").expect("a second grant");
    drop(a2);
    assert_eq!(kl.stats("a").expect("a").admitted_total, 2);

    let b1 = kl.acquire("b").expect("b grant");
    drop(b1);
    assert_eq!(kl.len(), 2);

    // Let both keys fall idle; "a" is the least recently used.
    std::thread::sleep(Duration::from_millis(150));

    // "c" misses a full table: the LRU idle key ("a") is evicted for it.
    let c = kl.acquire("c").expect("c evicts the LRU idle key");
    assert_eq!(kl.len(), 2, "the table stays bounded through the swap");
    assert!(
        kl.stats("a").is_none(),
        "the evicted key is unknown until touched again"
    );
    assert_eq!(
        kl.stats("b").expect("b survived").admitted_total,
        1,
        "the newer key kept its history"
    );
    assert_eq!(kl.stats("c").expect("c").admitted_total, 1);
    drop(c);

    // "d" on the evicted key "a": the table is full again, "b" is now the
    // LRU idle key, so "b" makes room — and "a" starts from a fresh
    // limiter: its counter is its own first grant, not the old history.
    let d = kl.acquire("a").expect("a is re-inserted from scratch");
    let fresh_a = kl.stats("a").expect("a is known again");
    assert_eq!(
        fresh_a.admitted_total, 1,
        "the fresh limiter counts only the new grant, not the old two"
    );
    assert_eq!(fresh_a.active, 1);
    drop(d);
    assert!(
        kl.stats("b").is_none(),
        "b was the LRU idle key evicted for a"
    );
    assert!(kl.stats("c").is_some(), "c was live and survived");
}

/// R1/S7: a key with an active lease is never evicted; when every entry is
/// live a new key is refused with `Overloaded` without allocating anything.
#[test]
fn active_lease_never_evicted_and_all_live_table_refuses() {
    let kl = keyed(2, Duration::from_millis(300));

    // Both table slots are held by live leases.
    let a_slot = kl.acquire("a").expect("a acquires");
    std::thread::sleep(Duration::from_millis(20));
    let b_slot = kl.acquire("b").expect("b acquires");
    assert_eq!(kl.len(), 2);

    // "c" misses a full table: "a" has an active lease and "b" was touched
    // recently, so every entry is live — "c" is refused at once and nothing
    // is allocated for it.
    std::thread::sleep(Duration::from_millis(50));
    match kl.acquire("c") {
        Err(AcquireError::Overloaded(_)) => {}
        Ok(_) => panic!("an all-live table must refuse a new key, never evict a lease"),
        Err(other) => panic!("an all-live table refuses as Overloaded, got {other:?}"),
    }
    assert_eq!(kl.len(), 2, "the refusal allocated nothing");
    assert!(
        kl.stats("c").is_none(),
        "the refused key was never inserted"
    );

    // The held leases are untouched by the refusal attempt.
    a_slot.extend(Duration::from_secs(1));
    assert_eq!(kl.stats("a").expect("a").active, 1);
    assert_eq!(kl.stats("b").expect("b").active, 1);

    // Release both leases and let them go idle: now a new key evicts the
    // least recently used idle key ("a", touched first).
    drop(a_slot);
    drop(b_slot);
    std::thread::sleep(Duration::from_millis(400));

    let d = kl.acquire("d").expect("d evicts an idle key");
    assert_eq!(kl.len(), 2);
    assert!(kl.stats("a").is_none(), "the oldest idle key was evicted");
    assert_eq!(kl.stats("b").expect("b").admitted_total, 1);
    drop(d);
}

/// R1/S7: `evict_idle` sweeps exactly the keys idle beyond `idle_ttl` —
/// recently touched keys survive, and a second sweep is a no-op.
#[test]
fn evict_idle_sweeps_exactly_keys_idle_beyond_ttl() {
    let kl = keyed(8, Duration::from_millis(100));

    // Three keys go idle; a fourth is touched right before the sweep.
    for name in ["old0", "old1", "old2"] {
        let slot = kl.acquire(name).expect("grant");
        drop(slot);
    }
    std::thread::sleep(Duration::from_millis(150));
    let fresh = kl.acquire("fresh").expect("grant");
    drop(fresh);
    assert_eq!(kl.len(), 4);

    let swept = kl.evict_idle();
    assert_eq!(swept, 3, "exactly the three idle keys were swept");
    assert_eq!(kl.len(), 1, "the recently touched key survived");
    for name in ["old0", "old1", "old2"] {
        assert!(kl.stats(name).is_none(), "{name} was idle and swept");
    }
    assert!(kl.stats("fresh").is_some(), "fresh is within idle_ttl");

    // Sweeping again finds nothing: the sweep is idempotent.
    assert_eq!(kl.evict_idle(), 0, "a second sweep is a no-op");
    assert_eq!(kl.len(), 1);
}

/// R1/S7: `stats(key)` is `None` for an unknown key and for an evicted one;
/// a key that was never touched never appears.
#[test]
fn stats_none_for_unknown_and_evicted() {
    let kl = keyed(2, Duration::from_millis(60));

    assert!(kl.stats("never").is_none(), "an untouched key is unknown");

    let k1 = kl.acquire("k1").expect("grant");
    drop(k1);
    std::thread::sleep(Duration::from_millis(120));
    let k2 = kl.acquire("k2").expect("grant");
    drop(k2);

    // "k3" misses a full table and evicts the idle "k1".
    let k3 = kl.acquire("k3").expect("grant");
    drop(k3);

    assert!(kl.stats("k1").is_none(), "the evicted key is unknown");
    assert!(kl.stats("k2").is_some(), "the live key is known");
    assert!(kl.stats("k3").is_some(), "the new key is known");
    assert!(kl.stats("never").is_none(), "still unknown");
}

/// R1/S7: `try_new` rejects `max_keys` 0 and a zero `idle_ttl`, each error
/// naming the rejected field.
#[test]
fn try_new_rejects_zero_max_keys_and_zero_idle_ttl_naming_the_field() {
    let config = base_config();

    let err = KeyedRateLimiter::try_new(
        config.clone(),
        KeyedOptions {
            max_keys: 0,
            idle_ttl: Duration::from_secs(1),
        },
    )
    .expect_err("max_keys 0 must be rejected");
    assert!(
        matches!(err, ConfigError::ZeroMaxKeys),
        "max_keys 0 is its own ConfigError variant, got {err:?}"
    );
    assert!(
        err.to_string().contains("max_keys"),
        "the error names the rejected field: {err}"
    );

    let err = KeyedRateLimiter::try_new(
        config.clone(),
        KeyedOptions {
            max_keys: 4,
            idle_ttl: Duration::ZERO,
        },
    )
    .expect_err("idle_ttl 0 must be rejected");
    assert!(
        matches!(err, ConfigError::ZeroIdleTtl),
        "idle_ttl 0 is its own ConfigError variant, got {err:?}"
    );
    assert!(
        err.to_string().contains("idle_ttl"),
        "the error names the rejected field: {err}"
    );

    // The smallest valid options are accepted.
    let kl = KeyedRateLimiter::try_new(
        config,
        KeyedOptions {
            max_keys: 1,
            idle_ttl: Duration::from_nanos(1),
        },
    );
    assert!(kl.is_ok(), "max_keys 1 and a positive idle_ttl are valid");
    assert!(kl.expect("ok").is_empty(), "a fresh table is empty");
}

/// The keyed refusal says the key table is full and names the `max_keys`
/// bound: kind, bound and the exact message (the wait-queue wording belongs
/// to `OverloadKind::WaitQueue`, never to a keyed refusal).
#[test]
fn key_table_overload_names_the_key_table_bound() {
    let kl = keyed(1, Duration::from_secs(60));
    let _hold = kl.acquire("a").expect("grant");
    match kl.acquire("b") {
        Err(AcquireError::Overloaded(err)) => {
            assert_eq!(err.kind, OverloadKind::KeyTable);
            assert_eq!(err.bound, 1, "the refusal names the max_keys bound");
            assert_eq!(
                err.to_string(),
                "rate limiter overloaded: the key table is full (1 live keys, \
                 max_keys=1); the request was refused without a ticket, \
                 capacity or rate token"
            );
        }
        Ok(_) => panic!("an all-live table must refuse a new key"),
        Err(other) => panic!("an all-live table refuses as Overloaded, got {other:?}"),
    }
}

/// R1/S2: clones share the same state — a grant taken through one clone is
/// visible through the other, and the table bound is shared.
#[test]
fn clone_shares_state() {
    let kl = keyed(2, Duration::from_secs(60));
    let clone = kl.clone();

    let slot = clone.acquire("shared").expect("grant through the clone");
    assert_eq!(kl.len(), 1, "the clone's insert is visible to the original");
    assert_eq!(
        kl.stats("shared").expect("shared").active,
        1,
        "the clone's grant is visible to the original"
    );
    drop(slot);
}

/// The idle clock starts from the last touch, not from creation: a key
/// touched after `idle_ttl` has passed is not idle yet.
#[test]
fn touch_resets_the_idle_clock() {
    let kl = keyed(2, Duration::from_millis(80));

    let slot = kl.acquire("k").expect("grant");
    drop(slot);
    std::thread::sleep(Duration::from_millis(120)); // "k" is now idle

    // Touching "k" again (a refused acquire still counts as an access)
    // restarts its idle clock, so a sweep right after keeps it.
    assert!(kl.try_acquire("k").is_some(), "touch through try_acquire");
    assert_eq!(kl.evict_idle(), 0, "the touched key is no longer idle");
    assert!(
        kl.stats("k").is_some(),
        "the touched key survived the sweep"
    );

    // Once the new idle window passes, it is swept.
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(kl.evict_idle(), 1, "the re-touched key goes idle again");
    assert!(kl.stats("k").is_none());
}
