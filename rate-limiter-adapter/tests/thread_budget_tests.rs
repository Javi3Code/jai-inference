//! Guard tests for the bounded-thread-spawn helper used by every test in
//! this crate.
//!
//! Background: this crate's benchmark binary once spawned raw OS threads
//! unbounded (up to 10,000 at once) and kernel-panicked the host twice.
//! Every spawn site in `tests/` must go through `common::spawn_bounded`,
//! and these tests pin the guard's behaviour: the budget default, the
//! environment override, the hard ceiling, and the refusal to exceed it.
//!
//! The tests here spawn no threads of their own: they exercise the pure
//! budget resolution and the admission check directly.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

// Compile-time invariants of the budget constants.
const _: () = assert!(
    common::DEFAULT_MAX_THREADS <= 32,
    "default budget must stay small"
);
const _: () = assert!(
    common::HARD_MAX_THREADS >= common::DEFAULT_MAX_THREADS,
    "hard ceiling must not be below the default budget"
);

#[test]
fn default_budget_is_small_and_under_the_hard_ceiling() {
    assert_eq!(
        common::resolve_budget(None),
        common::DEFAULT_MAX_THREADS,
        "no override means the default budget"
    );
}

#[test]
fn resolve_budget_honours_the_environment_variable() {
    assert_eq!(common::resolve_budget(Some("8")), 8);
    assert_eq!(common::resolve_budget(Some("32")), 32);
    assert_eq!(
        common::resolve_budget(Some(&common::HARD_MAX_THREADS.to_string())),
        common::HARD_MAX_THREADS
    );
}

#[test]
fn resolve_budget_clamps_above_the_hard_ceiling() {
    // The panic history: 7,824 and 9,003 threads. No override, however
    // large, may push the budget past the hard ceiling.
    assert_eq!(common::resolve_budget(Some("65")), common::HARD_MAX_THREADS);
    assert_eq!(
        common::resolve_budget(Some("10000")),
        common::HARD_MAX_THREADS
    );
    assert_eq!(
        common::resolve_budget(Some(&usize::MAX.to_string())),
        common::HARD_MAX_THREADS
    );
}

#[test]
#[should_panic(expected = "JAI_RL_TEST_MAX_THREADS")]
fn resolve_budget_rejects_garbage_with_a_message_naming_the_variable() {
    let _ = common::resolve_budget(Some("not-a-number"));
}

#[test]
#[should_panic(expected = "JAI_RL_TEST_MAX_THREADS")]
fn resolve_budget_rejects_an_empty_override() {
    let _ = common::resolve_budget(Some(""));
}

#[test]
fn admit_spawn_counts_live_threads_and_refuses_over_budget() {
    let live = Arc::new(AtomicUsize::new(2));

    // One slot left in a budget of 3: admitted, and the count returns to
    // the pre-spawn value once the guard drops (the spawned thread ended).
    {
        let guard = common::admit_spawn(&live, 3);
        assert_eq!(live.load(Ordering::SeqCst), 3);
        drop(guard);
    }
    assert_eq!(live.load(Ordering::SeqCst), 2);

    // Budget exhausted (live == budget): refusal must panic, name the
    // budget, and name the environment variable that overrides it.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        common::admit_spawn(&live, 2);
    }));
    let err = match outcome {
        Ok(()) => panic!("admit_spawn must refuse when the budget is exhausted"),
        Err(e) => e,
    };
    let message = err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| err.downcast_ref::<&str>().copied())
        .expect("panic payload must be a string");
    assert!(
        message.contains("2"),
        "refusal must name the budget (2), got: {message}"
    );
    assert!(
        message.contains("JAI_RL_TEST_MAX_THREADS"),
        "refusal must name the override variable, got: {message}"
    );
    // The refused spawn must not have incremented the counter.
    assert_eq!(live.load(Ordering::SeqCst), 2);
}

#[test]
fn thread_budget_follows_the_documented_resolution() {
    // The live budget read by spawn_bounded must equal the documented
    // resolution of the environment: the override when set, the default
    // when not (this also pins the default for a clean environment).
    let raw = std::env::var(common::BUDGET_ENV_VAR).ok();
    assert_eq!(
        common::thread_budget(),
        common::resolve_budget(raw.as_deref()),
        "thread_budget must resolve JAI_RL_TEST_MAX_THREADS exactly like resolve_budget"
    );
    if raw.is_none() {
        assert_eq!(
            common::thread_budget(),
            common::DEFAULT_MAX_THREADS,
            "without an override the budget is the documented default"
        );
    }
}
