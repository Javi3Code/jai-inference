//! `omlx-client serve`: a minimal forwarding proxy in front of the OMLX server.
//!
//! A client points at `http://127.0.0.1:<port>` (same path prefix as the
//! upstream base URL) and every request is forwarded with this binary's own
//! credentials — the client's key never reaches the upstream. Streaming
//! answers pass through byte for byte, so SSE keeps its cadence. `/healthz`
//! answers locally, without touching the upstream.
//!
//! The proxy exists to enforce the jai rate limiter: concurrency and RPM
//! limits are in-memory, so a per-invocation CLI client cannot share them
//! across processes — a long-running host is the only sound place for them.
//! Request bodies are forwarded byte for byte: the proxy never rewrites
//! history, which keeps the OMLX server's prefix cache intact — there is no
//! model-specific context logic; OMLX enforces its own context limit
//! internally. A client-supplied `priority` field
//! (the reserved scheduling hint, ODD gateway-control-dashboard T3,
//! S1/S8) is one of the fields carried through: forwarded byte for byte,
//! never parsed for admission, never used to reorder, shed or time
//! requests — inert until a future scheduler reads it. `--request-log`
//! appends one metadata-only JSON line per request the proxy answers —
//! forwarded requests (interrupted streams included), dead-upstream 502s
//! and admission refusals alike (never bodies, headers or credentials);
//! without the
//! flag the durable default
//! `~/.omlx/omlx-requests.jsonl` applies, so the usage/v1 source exists
//! without configuration. The log is bounded: it rotates at 64 MiB to
//! `<path>.1` (nan's usage-log discipline — a rotation that cannot complete
//! keeps the log writable through the existing file and retries; while
//! rotation keeps failing the log sheds lines instead of growing past the
//! cap, counted), and `/stats` reports its health (`request_log` section).
//! `GET /stats` answers locally, unthrottled and
//! without a slot, with live aggregates: TTFT and tok/s over a bounded recent
//! window plus the limiter snapshot plus the common metric section (the
//! unified-telemetry names both proxies share: `requests_total`,
//! `requests_failed_total`, `requests_rejected_total`) plus the cumulative
//! token totals settled from the per-request usage block
//! (`tokens.prompt_tokens_total`, `tokens.completion_tokens_total`,
//! `tokens.reasoning_tokens_total`, `tokens.cached_tokens_total` — what was
//! actually served, never the reserved budget) plus, when the opt-in
//! adaptive overload controller is enabled, an `adaptive` section (the
//! EWMA-smoothed pressure score, the effective limits, the pause state and
//! the sampler health).
//! Every response that reached the limiter
//! carries backpressure headers — `X-Omlx-Queue-Wait-Ms` (milliseconds the
//! request blocked acquiring a lease, 0 when it did not queue) and
//! `X-Omlx-Limiter-In-Use` (`in_use/max_concurrent`) — so an agent can tell
//! "queued behind you" from "server slow" and adapt instead of timing out
//! blindly. Whenever the adapter has a RPM policy, every response the proxy
//! emits itself — proxied answers (including the 502 that stands in for a
//! failed proxying) and its own refusals — also carries the IETF draft-12
//! structured headers `RateLimit-Policy` and `RateLimit` (R5/S8), reporting
//! the policy and the current budget; they are absent when RPM limiting is
//! off, and `/healthz` and `/stats` never carry them. An optional `max_tokens_per_minute` limit adds token-aware
//! admission (the LiteLLM `tpm_limit` pattern): every request reserves its
//! estimate — body chars/4 plus `max_tokens`, else a documented fallback —
//! against a sliding one-minute budget before taking a lease, and settles
//! the real usage when the exchange ends, so a 40K-token context turn
//! cannot starve 30-token tool pings. Session watching and compaction
//! (removed in `5726d38`, ADR 0001) stay removed: this is forwarding +
//! limits + `/healthz` + `/stats`, nothing else.
mod adaptive;
mod admin;
mod admission;
mod forward;
pub(crate) mod loop_guard;
mod request_log;
mod server;
mod streaming;
mod telemetry;

pub use server::run;

// The test module stays one coherent module (it shares the limiter/stub/
// route helpers across groups) and sees every moved item through the globs
// in its own header.
#[cfg(test)]
mod tests;
