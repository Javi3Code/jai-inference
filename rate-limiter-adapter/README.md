# jai-inference-rate-limiter-adapter

Slot-based concurrency control with TTL reclamation and an exact sliding-window
RPM limiter, for AI inference providers. Zero external dependencies.

- Acquire a **Slot**, hold it while making the request, drop it when done.
- Leases held past `slot_ttl` are reclaimed lazily (on any acquire, or via
  `reclaim()`), so the pool never starves and never exceeds `max_concurrent`.
- A legitimately long request renews its lease with `Slot::extend` instead of
  being reclaimed mid-flight.
- Optional requests-per-window limiting (`max_requests_per_minute` +
  `rate_window`) on an exact sliding window.
- **FIFO-fair** admission: blocking waiters are served strictly in ticket
  order, and `try_acquire` never takes capacity from under a parked waiter.
- `stats()` exposes cheap, dependency-free counters: active, available,
  waiting, expired leases, RPM usage.

## Usage

```rust
use jai_inference_rate_limiter_adapter::{Config, RateLimiter};
use std::time::Duration;

// The builder validates the config. `build()` panics on degenerate values
// (max_concurrent(0), zero slot_ttl or rate_window, a zero rpm limit, absurd
// RPM limits); `try_build()` returns `ConfigError` instead.
let config = Config::builder()
    .max_concurrent(5)
    .slot_ttl(Duration::from_secs(300))
    .max_requests_per_minute(60)
    .try_build()
    .expect("valid configuration");
let rl = RateLimiter::new(config);

// Unbounded wait:
let slot = rl.acquire().expect("acquired");

// Or bounded: waits for BOTH capacity and rate budget, gives up with
// `AcquireTimeout` without consuming a rate token:
let slot = rl.try_acquire_for(Duration::from_secs(2)).expect("acquired");

// A request that legitimately runs long keeps its capacity:
slot.extend(Duration::from_secs(60));
// ... make the inference request ...
drop(slot); // returns the slot to the pool

let s = rl.stats();
println!(
    "active={} available={} waiting={} expired_total={} rpm={:?}/{:?}",
    s.active, s.available, s.waiting, s.expired_total, s.rpm_used, s.rpm_limit
);
```

## Consuming it from another crate

The crate is provider-agnostic and dependency-free: depend on it and use the
crate root only (`Config`, `Builder`, `ConfigError`, `RateLimiter`, `Slot`,
`Stats`, `AcquireTimeout`, `ExhaustedError`). Nothing else is public, and no
consumer needs to reach into internals.

A runnable, self-contained consumer program ships with the crate and uses the
public API alone (no `unsafe`, no internals, no third-party crates). It builds
a config through `try_build`, acquires a lease, extends it, reads `stats()`,
handles the `try_build` validation errors and a `try_acquire_for` timeout:

```sh
cargo run -p jai-inference-rate-limiter-adapter --example consumer_flow
```

The same flow is asserted as an integration test over the public path in
`tests/consumer_api_tests.rs` (`cargo test -p jai-inference-rate-limiter-adapter --test consumer_api_tests -- --test-threads=1`),
including that leases never exceed the configured capacity and that a bounded
acquisition times out instead of hanging.

**Two error types a caller must handle:**

- `ConfigError` — returned by `Builder::try_build()` for a degenerate
  configuration, one variant per rejected field. Handle it (report, fix the
  config, fall back to defaults) instead of unwrapping a user-supplied config.
- `AcquireTimeout` — returned by `RateLimiter::try_acquire_for()` when no slot
  was granted before the caller's deadline. Giving up consumes no rate token;
  retry later or fail the request.

`RateLimiter::acquire()` returns a third type, `ExhaustedError`, which is
unreachable through a validated builder: every configuration that could
permanently refuse every acquisition (zero `max_concurrent`, a
`max_requests_per_minute` of zero) is rejected by `try_build` / `build`.
Only a hand-built `Config` literal that bypasses the builder can still
exhaust; `None` for `max_requests_per_minute` means no rate limit at all.

**`build()` panics by contract; `try_build()` is the non-panicking path.**
`Builder::build()` panics with an actionable message on any configuration that
would produce a silently broken limiter (`max_concurrent(0)`, a zero
`slot_ttl`, a zero `rate_window`, a `max_requests_per_minute` of zero, an absurd
RPM limit). If the configuration
can be wrong at runtime — a config file, a CLI flag, an environment variable —
call `try_build()` and handle `ConfigError`. `build()` is for constants and
tests where a wrong value is a programming error worth panicking on.

## Invariants you must not misunderstand

**Reclamation is not cancellation.** A reclaimed lease is **not** proof that
the underlying request stopped. Reclaim frees *logical* capacity only: the HTTP
request behind a zombie lease may still be in flight, still consuming the
provider's resources, and this crate has no way to observe or cancel it.
Enforcing a real timeout on your HTTP request is the caller's responsibility.

**Late drops and renewals are generation-guarded.** Every lease carries a
generation number. A `Slot` dropped — or extended — after its lease was
reclaimed is a no-op: it can never resurrect capacity or release a lease that
reused its slot id.

**FIFO-fair.** Every blocking waiter (`acquire` / `try_acquire_for`) takes a
monotonically increasing ticket when it starts waiting. A waiter may take
capacity only while it holds the lowest outstanding ticket (the head) **and**
both capacity and the rate budget allow. A head blocked *only* by the rate
budget holds the head position (head-of-line): a capacity-ready waiter behind
it waits its turn. That cannot deadlock — the sliding window always frees a
grant at a finite, known instant, and every parked waiter computes that same
wake deadline, so the head always wakes and admits when the budget returns.
`try_acquire` never takes capacity while any waiter is parked: it returns
`None` ("would block") instead, so it can never barge ahead of or starve a
parked thread. On release, reclaim, admission or retirement, exactly the
waiters that could now proceed are signalled — each through the signal it
registered in the ticket queue (a per-waiter condvar), never a storm and
never a wake aimed at the wrong waiter. A waiter that times out or gives up
retires its ticket and its signal without leaking or stalling the queue.

**No wake can be lost.** Signalling always happens under the state lock, and
a waiter rechecks the state under that same lock immediately before parking
on its own signal, so no signal can race the park; every park additionally
carries a bounded timeout (a lease deadline, the rate window's slide edge, or
the caller's deadline), so even a wake with no event behind it expires on its
own. No waiter can remain parked after the queue drains.

**`stats()` is a snapshot.** Fields are read one at a time under the existing
locks; counters can change between fields. Fine for dashboards and logs, not
for exact invariants.

## Thread budget and benchmarks

This crate's test suite once spawned raw OS threads without any bound — up to
1,000 at once in one test and 10,000 parked waiters in another — and because
`cargo test` runs tests in parallel, several thousand threads existed at once.
Twice this kernel-panicked the host, with 7,824 and 9,003 threads observed in
the benchmark test binary (`benchmarks-*`). The suite is now structurally
incapable of doing that again:

- **Thread budget.** Every thread spawn under `tests/` goes through
  `spawn_bounded` in `tests/common/mod.rs`, which attributes live spawns to
  the spawning test and refuses to exceed the budget with a panic naming the
  budget and the override variable. Default budget: **32** threads per test.
- **Override.** `JAI_RL_TEST_MAX_THREADS=<n>` (values 1..=64). An override
  above the hard ceiling of **64** is clamped by the code itself; invalid
  values panic. Lowering the budget below a test's fixed worker count scales
  that test's fan-out down instead of failing it.
- **Benchmarks are opt-in.** The timing/throughput exercises in
  `tests/benchmarks.rs` (deep-queue admissions, throughput) are marked
  `#[ignore]` and never run in a routine `cargo test`; each names its exact
  opt-in invocation. Correctness assertions stay in the default run and do
  not depend on timing; performance numbers are printed, not asserted, except
  two kept generous order-of-magnitude bounds (the deep-queue `< 1 s`
  admission bound and the throughput `< 1 s` completion bound), noted inline.
- **Do not run benchmarks while the host holds a 42 GB model resident.** The
  kernel-panic history above happened under that condition; a measurement is
  worthless if it takes the machine down.

Exact commands (always single-threaded; never run the test binary without
`--test-threads=1`):

```sh
# Correctness set (default run, single-threaded harness)
cargo test --test benchmarks -- --test-threads=1

# Opt-in timing exercises
cargo test --test benchmarks -- --include-ignored --test-threads=1

# With a budget override (clamped to the hard ceiling of 64)
JAI_RL_TEST_MAX_THREADS=16 cargo test --test benchmarks -- --test-threads=1
```

This crate has no criterion harness today, so criterion flags do not apply.
If a criterion benchmark is ever added here, it must run with
`--sample-size 10 --measurement-time 2`, single-threaded, and under the same
thread budget and 42 GB-residency constraint.

**Dimensions this host cannot measure safely:** the 1,000-thread fan-out and
the 10,000-waiter deep queue that the old `tests/benchmarks.rs` spawned are
not run here anymore. The deep-queue property is still measured at the
thread-budget dimension (default 32 waiters); extrapolating that result to
1,000 or 10,000 waiters is not a measurement on this host and is not claimed.

## Validation gate

```sh
cargo fmt --check
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test --all
```