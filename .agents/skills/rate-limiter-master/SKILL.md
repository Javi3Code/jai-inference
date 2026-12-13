---
name: rate-limiter-master
description: "rate limiter, rate-limiter-adapter, semaphore, slot pool, sliding window, RPM limit, max_concurrent, slot_ttl, zombie lease, TTL reclaim. Master skill for the zero-dependency Rust rate limiter core: invariants, file routing, and consumer wiring."
license: Apache-2.0
metadata:
  author: gentleman-programming
  version: "1.0"
---

## Activation Contract

Invoke when changing `rate-limiter-adapter/` (the core crate), its public API, or when wiring a consumer to the limiter.

**Do NOT activate for:**
- omlx-client or nan relay internals — route to `omlx-provider-master` / `nan-master`.
- nan cluster configuration or model selection — use the ai_suite `nan-builders` skill.

## Hard Rules

- The pool never exceeds `max_concurrent`; reclaimed ids return to the free list.
- A late `Slot::drop` after reclaim is a no-op — never remove the generation check in `src/semaphore.rs`.
- A zombie = a lease held longer than `slot_ttl`; reclaim is lazy (acquire paths + `RateLimiter::reclaim`). Never add a background thread.
- Consumers acquire only via `RateLimiter::acquire` / `try_acquire` with `Config` (`max_concurrent`, `max_requests_per_minute`, `slot_ttl`, `rate_window`). Never bypass acquire to throttle.
- Zero external dependencies: pure `std::sync` + `std::time`. No new crates without explicit instruction.
- Degenerate config (zero concurrency or zero RPM) surfaces `ExhaustedError`, never hangs.

## Decision Gates

| Change | File |
| --- | --- |
| Slot pool, TTL, reclaim, generations, blocking acquire | `rate-limiter-adapter/src/semaphore.rs` |
| RPM sliding window | `rate-limiter-adapter/src/window.rs` |
| Public API, Config/Builder, RateLimiter facade | `rate-limiter-adapter/src/lib.rs` |
| Consumer wiring (lease placement, health endpoints) | the consumer's serve code, e.g. `providers/omlx/src/serve.rs` |

## Execution Steps

1. Read `references/architecture.md` before touching concurrency code.
2. Change the routed file; keep every invariant above.
3. Add or extend behavior-level tests in `rate-limiter-adapter/tests/` (through the public API).
4. Verify: `cargo test --workspace` from the repo root (core + `providers/omlx`).
5. If the public API changed, update the root `README.md` usage example and the consumer.

## Output Contract

- Report files changed, exact commands with exit codes, test counts.
- State which invariant(s) the change touches and how tests prove them.
- Flag any invariant you could not preserve.

## References

- [architecture](references/architecture.md) — semaphore/window/TTL design and the consumer wiring pattern
- [omlx-provider-master](../omlx-provider-master/SKILL.md) — the reference consumer's own skill
