# jai-inference-rate-limiter-adapter

Slot-based concurrency control with lazy TTL reclamation and an exact
sliding-window requests-per-minute limiter, for AI inference providers. Zero
external dependencies: `std::sync` and `std::time` only.

Acquire a `Slot`, hold it during the request, drop it when done. A lease older
than `slot_ttl` is a zombie: it is reclaimed lazily on acquire (or by
`reclaim()`) so the pool never starves, and the pool never exceeds
`max_concurrent`. A request that legitimately runs long renews its lease with
`Slot::extend`. RPM limiting is optional and composed with concurrency: a
request needs both free capacity and rate budget.

## Use it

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

The crate root is the whole public surface: `Config`, `Builder`, `ConfigError`,
`RateLimiter`, `Slot`, `Stats`, `AcquireTimeout`, `ExhaustedError`. No consumer
needs to reach into internals.

```sh
cargo run -p jai-inference-rate-limiter-adapter --example consumer_flow
cargo test -p jai-inference-rate-limiter-adapter --test consumer_api_tests -- --test-threads=1
```

`examples/consumer_flow.rs` is a self-contained consumer program over the public
API alone (no `unsafe`, no internals, no third-party crates); the same flow is
asserted in `tests/consumer_api_tests.rs`, including that leases never exceed
the configured capacity and that a bounded acquisition times out instead of
hanging.

## Errors a caller must handle

| Type | Returned by | Meaning |
| --- | --- | --- |
| `ConfigError` | `Builder::try_build()` | a degenerate configuration, one variant per rejected field |
| `AcquireTimeout` | `RateLimiter::try_acquire_for()` | no slot granted before the deadline; consumes no rate token |
| `ExhaustedError` | `RateLimiter::acquire()` | unreachable through a validated builder — only a hand-built `Config` literal that bypasses it can still exhaust |

Call `try_build()` and handle `ConfigError` for anything that can be wrong at
runtime — a config file, a CLI flag, an environment variable. `build()` panics by
contract and is for constants and tests, where a wrong value is a programming
error worth panicking on. `None` for `max_requests_per_minute` means no rate
limit at all.

## Invariants you must not misunderstand

**Reclamation is not cancellation.** A reclaimed lease is not proof that the
underlying request stopped. Reclaim frees logical capacity only: the request
behind a zombie lease may still be in flight and still consuming the provider's
resources. Enforcing a real timeout on your HTTP request is the caller's job.

**Late drops and renewals are generation-guarded.** Every lease carries a
generation number. A `Slot` dropped — or extended — after its lease was
reclaimed is a no-op: it can never resurrect capacity or release a lease that
reused its slot id.

**FIFO-fair.** Every blocking waiter (`acquire` / `try_acquire_for`) takes a
monotonically increasing ticket. A waiter may take capacity only while it holds
the lowest outstanding ticket and both capacity and the rate budget allow. A
head blocked only by the rate budget holds the head position (head-of-line);
that cannot deadlock, because the sliding window frees a grant at a finite,
known instant and every parked waiter computes the same wake deadline.
`try_acquire` never takes capacity while any waiter is parked: it returns `None`
("would block") instead, so it can never barge ahead of or starve a parked
thread. Each waiter parks on its own signal registered in the ticket queue, so a
release signals exactly the waiters that could proceed — never a storm, never the
wrong waiter. A waiter that times out or gives up retires its ticket and signal
without leaking or stalling the queue.

**No wake can be lost.** Signalling always happens under the state lock, and a
waiter rechecks the state under that same lock immediately before parking on its
own signal, so no signal can race the park. Every park also carries a bounded
timeout (a lease deadline, the rate window's slide edge, or the caller's
deadline), so a park with no event behind it expires on its own.

**`stats()` is a snapshot.** Fields are read one at a time under the existing
locks; counters can change between fields. Fine for dashboards and logs, not for
exact invariants.

## Thread budget and benchmarks

This crate's test suite once spawned raw OS threads without any bound — up to
1,000 at once in one test and 10,000 parked waiters in another — and because
`cargo test` runs tests in parallel, thousands of threads existed at once and
twice panicked the host kernel (7,824 and 9,003 threads observed in the
benchmark test binary, `benchmarks-*`). The suite is now structurally incapable
of repeating that:

- **Thread budget.** Every thread spawn under `tests/` goes through
  `spawn_bounded` in `tests/common/mod.rs`, which attributes live spawns to the
  spawning test and refuses to exceed the budget with a panic naming the budget
  and the override variable. Default: **32** threads per test.
- **Override.** `JAI_RL_TEST_MAX_THREADS=<n>` (values 1..=64). A value above the
  hard ceiling of **64** is clamped by the code itself; invalid values panic.
  Lowering the budget below a test's fixed worker count scales that test's
  fan-out down instead of failing it.
- **Benchmarks are opt-in.** The timing and throughput exercises in
  `tests/benchmarks.rs` are marked `#[ignore]` and never run in a routine
  `cargo test`; each names its exact opt-in invocation. Correctness assertions
  stay in the default run and do not depend on timing; performance numbers are
  printed, not asserted, except two kept generous order-of-magnitude bounds (the
  deep-queue `< 1 s` admission bound and the throughput `< 1 s` completion
  bound), noted inline.
- **Do not run benchmarks while the machine holds a 42 GB model resident.** The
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

This crate has no criterion harness today, so criterion flags do not apply. A
criterion benchmark added here later must run with `--sample-size 10
--measurement-time 2`, single-threaded, under the same thread budget and the
same resident-model constraint.

**Dimensions this crate no longer measures:** the 1,000-thread fan-out and the
10,000-waiter deep queue the old `tests/benchmarks.rs` spawned. The deep-queue
property is measured at the thread-budget dimension (default 32 waiters);
extrapolating that result to 1,000 or 10,000 waiters is not claimed.

## Validation gate

```sh
cargo fmt --check
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test --all
```

## License

MIT — see [LICENSE](../LICENSE).
