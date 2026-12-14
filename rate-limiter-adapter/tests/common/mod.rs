//! Shared, bounded thread-spawn guard for this crate's tests.
//!
//! # Why this module exists
//!
//! The benchmark test binary in this crate once spawned raw OS threads
//! without any bound — including 1,000 at once in one test and 10,000
//! parked waiters in another — and `cargo test` ran the tests in parallel,
//! so several thousand threads existed simultaneously. Twice this kernel-
//! panicked the host (spinlock timeout in `com.apple.kec.pthread`, all CPUs
//! stopped, blamed on `benchmarks-*`). A measurement is worthless if it
//! takes the machine down.
//!
//! Every spawn site under `tests/` must go through [`spawn_bounded`]. The
//! guard attributes live spawns to the test thread that spawned them, so
//! each individual test may never have more than [`thread_budget`] threads
//! of its own outstanding (spawned but not yet finished). A test cannot
//! accidentally spawn thousands of threads: the 33rd concurrent spawn in
//! one test panics with a message naming the budget and the override
//! variable.
//!
//! # Budget
//!
//! - Default: [`DEFAULT_MAX_THREADS`] (32). Rationale: the largest fan-out
//!   any correctness test in this crate legitimately needs is the peak-
//!   concurrency gauge (20 workers) plus slack; 32 covers every default
//!   test with room to spare while keeping the whole-binary worst case an
//!   order of magnitude below the ~7,800-thread level that panicked the
//!   host.
//! - Override: environment variable [`BUDGET_ENV_VAR`] (`JAI_RL_TEST_MAX_THREADS`).
//! - Hard ceiling: [`HARD_MAX_THREADS`] (64). The code enforces it itself:
//!   an override above the ceiling is clamped, never honoured. The
//!   kernel-panic history is the reason a ceiling exists at all.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Default per-test thread budget. See the module docs for the rationale.
pub const DEFAULT_MAX_THREADS: usize = 32;

/// Hard ceiling the code enforces itself, regardless of the override.
pub const HARD_MAX_THREADS: usize = 64;

/// Environment variable that overrides [`DEFAULT_MAX_THREADS`]. Values
/// above [`HARD_MAX_THREADS`] are clamped to it; invalid values panic.
pub const BUDGET_ENV_VAR: &str = "JAI_RL_TEST_MAX_THREADS";

/// Resolve the budget from a raw override value (`None` when unset).
///
/// Pure so it is testable without touching process environment variables:
/// `None` yields [`DEFAULT_MAX_THREADS`]; a valid number yields it; a
/// number above [`HARD_MAX_THREADS`] is clamped to the ceiling; anything
/// else panics with a message naming [`BUDGET_ENV_VAR`].
pub fn resolve_budget(raw: Option<&str>) -> usize {
    let Some(raw) = raw else {
        return DEFAULT_MAX_THREADS;
    };
    let parsed: usize = raw.parse().unwrap_or_else(|_| {
        panic!(
            "{BUDGET_ENV_VAR}={raw:?} is not a valid positive integer; \
             using a number between 1 and {HARD_MAX_THREADS} (default {DEFAULT_MAX_THREADS})"
        )
    });
    if parsed == 0 {
        panic!(
            "{BUDGET_ENV_VAR}=0 would forbid every spawn; \
             use a number between 1 and {HARD_MAX_THREADS} (default {DEFAULT_MAX_THREADS})"
        );
    }
    parsed.min(HARD_MAX_THREADS)
}

/// The effective budget for this process: the override from
/// [`BUDGET_ENV_VAR`], clamped to [`HARD_MAX_THREADS`], or the default.
pub fn thread_budget() -> usize {
    resolve_budget(std::env::var(BUDGET_ENV_VAR).ok().as_deref())
}

/// Live spawns attributed to one spawning thread. Decremented by the
/// spawned thread when it finishes (including on panic, via `Drop`).
static LIVE_BY_SPANNER: Mutex<Option<HashMap<std::thread::ThreadId, Arc<AtomicUsize>>>> =
    Mutex::new(None);

/// Guard that decrements the live-spawn count when dropped — including
/// when the spawned thread unwinds, so a panicking worker can never leak
/// budget.
pub struct SpawnGuard(Arc<AtomicUsize>);

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Admit one spawn against `live`, given `budget`. Increments `live` and
/// returns a [`SpawnGuard`], or panics naming the budget and
/// [`BUDGET_ENV_VAR`] when `live >= budget`. The refused spawn never
/// increments the counter.
pub fn admit_spawn(live: &Arc<AtomicUsize>, budget: usize) -> SpawnGuard {
    let prev = live.fetch_add(1, Ordering::SeqCst);
    if prev >= budget {
        live.fetch_sub(1, Ordering::SeqCst);
        panic!(
            "thread budget exceeded: this test already has {prev} thread(s) \
             live and is not allowed to spawn more (budget {budget}, default \
             {DEFAULT_MAX_THREADS}, hard ceiling {HARD_MAX_THREADS}). Reduce the \
             spawn count, or override with {BUDGET_ENV_VAR}=<1..={HARD_MAX_THREADS}>. \
             Unbounded fan-out kernel-panicked this host twice; see \
             rate-limiter-adapter/README.md, 'Thread budget and benchmarks'."
        );
    }
    SpawnGuard(Arc::clone(live))
}

/// Spawn one OS thread, counted against the spawning test's thread budget.
///
/// This is the only sanctioned way for a test under `tests/` to create a
/// thread. The returned handle behaves like `std::thread::spawn`'s; the
/// budget slot is released when the spawned thread finishes.
pub fn spawn_bounded<F, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let spanner = std::thread::current().id();
    let live = {
        let mut registry = LIVE_BY_SPANNER.lock().unwrap_or_else(|e| e.into_inner()); // poison-tolerant: a panicking test must not disable the guard
        let registry = registry.get_or_insert_with(HashMap::new);
        registry
            .entry(spanner)
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
            .clone()
    };
    let guard = admit_spawn(&live, thread_budget());
    std::thread::spawn(move || {
        // Released when this thread finishes, panic included.
        let _guard = guard;
        f()
    })
}
