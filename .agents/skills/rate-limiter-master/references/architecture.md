# Rate limiter core architecture

Crate: `rate-limiter-adapter/` — workspace member, zero external dependencies (pure `std::sync` + `std::time`). Grounding: `odd/tasks/nan-rpm-rate-limiter.md` (concurrency rewrite + RPM window).

## Components

- `src/lib.rs` — public API: `Config` + `Builder` (`max_concurrent`, `slot_ttl`, `max_requests_per_minute`, `rate_window`), `RateLimiter` (`acquire`, `try_acquire`, `reclaim`, `count_expired`), `Slot`, `ExhaustedError`.
- `src/semaphore.rs` — bounded slot pool under one `Mutex<PoolState>` + `Condvar`. Each lease carries `(id, generation)`; the TTL deadline starts at acquire. Reclaim is lazy: inside acquire paths and `reclaim_expired()`; no background thread. Reclaimed ids return to the free list; a stale `Slot::drop` (generation mismatch) is a no-op, so zombie drops can never resurrect capacity. Blocking acquire is deadline-aware (`wait_timeout` on the earliest lease expiry or RPM window slide) — no busy-poll, no starvation. Zero-limit configs return `ExhaustedError` instead of parking.
- `src/window.rs` — exact sliding-window RPM limiter: a `VecDeque<Instant>` of grant timestamps, pruned per call, memory bounded by `limit`. Composed into acquire: a request needs both free capacity and rate budget.

## Invariants (regression-tested)

- `in_use <= max_concurrent` at all times; reclaimed ids are reusable — pinned by `reclaim_returns_ids_to_free_list` (`src/semaphore.rs` tests).
- Zero limits surface exhaustion instead of hanging — pinned by `degenerate_zero_limits_surface_exhausted`.
- Test files: `tests/rate_limiter_tests.rs`, `tests/rpm_tests.rs`, `tests/benchmarks.rs`.

## Consumer wiring pattern (reference: providers/omlx serve)

Per `odd/tasks/omlx-adapter-wire.md` and `providers/omlx/src/serve.rs`:

- Path dependency on the adapter; `Config` built from layered limits (env `OMLX_LIMITS_JSON` > config file `limits` > defaults) in `providers/omlx/src/config.rs`.
- The lease is acquired after the request body is read and before the upstream connection opens; the `Slot` is held RAII-style through forwarding (`let _lease = acquire_lease(...)`).
- `/healthz` and `/stats` answer locally, unthrottled.
- Blocking `acquire()` is the backpressure mechanism; `503` is returned only for degenerate (zero-limit) configs, never as a hang.
- `slot_ttl` default = the client's `READ_TIMEOUT`, so a live generation never becomes a zombie.
