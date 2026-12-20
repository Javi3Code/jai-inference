//! The upstream exchange helpers: lease acquisition and the bounded
//! retry policy (trigger classification, the idempotency gate, backoff and
//! the retry wait).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::http;
use jai_inference_rate_limiter_adapter::RateLimiter;

use super::server::UPSTREAM_POLL_INTERVAL;

/// Upstream response headers the proxy passes through instead of flattening.
/// Today: `Retry-After` on a 429, so a rate-limited client can honour the
/// upstream's own backoff instead of guessing.
pub(super) fn passthrough_headers(head: &http::ResponseHead) -> Vec<(&'static str, String)> {
    if head.status == 429 {
        if let Some(retry_after) = head.header("retry-after") {
            return vec![("Retry-After", retry_after.to_string())];
        }
    }
    Vec::new()
}

/// Acquire a rate-limit lease for forwarding one request. Blocks while the
/// limiter is at capacity (backpressure). `Err` carries a [`LeaseRefusal`]:
/// the limiter's `AcquireError` rendered to text, answered with 503 in the
/// proxy's overload shape instead of hanging.
pub(super) fn acquire_lease(
    limiter: &RateLimiter,
) -> Result<jai_inference_rate_limiter_adapter::Slot, LeaseRefusal> {
    limiter.acquire().map_err(lease_refusal)
}

/// A lease refusal rendered for the client: the message for the 503 body
/// plus an optional `Retry-After` (seconds). Only the `Overloaded` shed
/// (bounded `max_waiters` queue full) carries the hint — a client backed
/// off by one second instead of hammering a full queue; `Exhausted` (and
/// the unreachable `TimedOut` on the unbounded acquire) carry none.
#[derive(Debug)]
pub(super) struct LeaseRefusal {
    pub(super) message: String,
    pub(super) retry_after: Option<u64>,
}

/// Map the limiter's error contract (S4) to the client-facing refusal:
/// every variant keeps the existing 503 overload shape (the message); only
/// `Overloaded` adds `Retry-After: 1` (S9). `CostTooLarge` (R2) is
/// unreachable here: the proxy acquires with cost 1 against a validated
/// non-zero limit, so a cost can never exceed it.
pub(super) fn lease_refusal(err: jai_inference_rate_limiter_adapter::AcquireError) -> LeaseRefusal {
    let retry_after = match err {
        jai_inference_rate_limiter_adapter::AcquireError::Overloaded(_) => Some(1),
        jai_inference_rate_limiter_adapter::AcquireError::Exhausted(_)
        | jai_inference_rate_limiter_adapter::AcquireError::TimedOut(_)
        | jai_inference_rate_limiter_adapter::AcquireError::CostTooLarge(_)
        | jai_inference_rate_limiter_adapter::AcquireError::UnknownClass(_) => None,
    };
    LeaseRefusal {
        message: format!("rate limiter rejected the request: {err}"),
        retry_after,
    }
}

// ── The bounded retry policy (ODD omlx-retry-backoff T1, S1/S3/S4) ──
//
// The policy mirrors nan's relay (`providers/nan/internal/relay/relay.go:
// 109-163, 988-1160`): a retry fires only BEFORE the first upstream byte
// is forwarded, the admission lease is released during the backoff wait and
// re-acquired under the gates before the next attempt, and a client
// disconnect during the wait aborts the retry. The omlx proxy buffers the
// whole request body in memory, so every attempt re-wraps the same bytes —
// nan's `maxRetryBodyBytes` bound has no analogue here.

/// The whole retry rule for upstream statuses (S3, mirroring nan's
/// `retryableStatus`): the 5xx range except 501 and 505 — the two 5xx that
/// name a permanent defect (the server does not implement the request, or
/// does not speak the request's HTTP version) which no amount of retrying
/// would change. 429 is NOT a trigger here: the omlx proxy forwards the
/// upstream's `Retry-After` to the client ([`passthrough_headers`]), and
/// the local model server's 429 is the client's to back off on.
pub(super) fn retryable_upstream_status(status: u16) -> bool {
    (500..=599).contains(&status) && status != 501 && status != 505
}

/// The deterministic validity rule the retry gate applies to the inbound
/// `Idempotency-Key` header (ODD jai-inference-audit-2026-12-20 S3):
/// present, non-empty, at most 255 bytes, and every byte visible ASCII
/// (0x21..=0x7E) — which excludes CR/LF, every control character, the
/// space, and every non-ASCII byte. Over the allowed set the byte count is
/// the character count. The proxy checks only the header's presence and
/// format, never the upstream's idempotency semantics: the caller supplies
/// the guarantee that the key identifies one operation.
pub(super) fn valid_idempotency_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.bytes().all(|byte| (0x21..=0x7E).contains(&byte))
}

/// Classify an `open_watched` failure for the retry decision (S3). The
/// error strings are the stable shapes `http::open_watched` renders. The
/// retryable set is the connection-level transport failure — connect,
/// send, EOF, reset. The proxy's own deadlines stay single-attempt (another
/// attempt would triple the caller's wait on an upstream that only needs
/// time — nan's header-deadline exclusion), and a client departure is never
/// retried (there is no client left to serve).
pub(super) fn retry_transport_failure(err: &str) -> bool {
    if err.starts_with("cannot reach") || err.starts_with("cannot resolve") {
        return true;
    }
    if err.starts_with("sending request to") {
        return true;
    }
    if let Some(rest) = err.strip_prefix("reading response head: ") {
        let lower = rest.to_ascii_lowercase();
        return lower.contains("connection closed before status line")
            || lower.contains("connection reset")
            || lower.contains("broken pipe");
    }
    false
}

/// The capped exponential backoff with full jitter (S3, mirroring nan's
/// `backoffDelay`): attempt 1 waits in `[0, base)`, attempt 2 in
/// `[0, 2·base)`, and so on, capped at `max`. The jitter source is the
/// wall clock's sub-second nanoseconds — no dependency, and a retry storm
/// cannot synchronise on the same instant.
pub(super) fn backoff_delay(attempt: u64, base: Duration, max: Duration) -> Duration {
    let exponent = attempt.saturating_sub(1).min(16);
    let scaled = base.saturating_mul(2u32.pow(exponent as u32));
    let window = scaled.min(max);
    let window_nanos = window.as_nanos().min(u64::MAX as u128) as u64;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::from(since.subsec_nanos()))
        .unwrap_or(0);
    Duration::from_nanos(nanos % window_nanos.max(1))
}

/// An upstream `Retry-After` in whole seconds, honoured and capped (S3,
/// mirroring nan's `retryDelay` seconds branch): a negative value waits 0;
/// an unreadable value (an HTTP-date, garbage) falls back to the capped
/// backoff — the local model server states whole seconds.
pub(super) fn retry_after_wait(head: &http::ResponseHead, cap: Duration) -> Option<Duration> {
    let raw = head.header("retry-after")?.trim();
    let seconds: i64 = raw.parse().ok()?;
    Some(Duration::from_secs(seconds.max(0) as u64).min(cap))
}

/// Wait `wait` before the next attempt, aborting at once when the client
/// leaves (S4): the wait is sliced by the eager-disconnect poll, so a
/// client that departs during the backoff ends the request — never a second
/// upstream attempt for a client that is gone. Returns `false` when the
/// client left.
pub(super) fn wait_for_retry(wait: Duration, disconnected: &mut dyn FnMut() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if disconnected() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep(UPSTREAM_POLL_INTERVAL.min(deadline - now));
    }
}
