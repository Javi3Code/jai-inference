//! The /stats aggregates and the response-header telemetry: counters, the
//! bounded recent window, backpressure and rate-limit headers, tok/s and the
//! UTC timestamp formatting.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::config;
use jai_inference_rate_limiter_adapter::RateLimiter;

use super::adaptive::AdaptiveController;
use super::admission::{BodyBudget, TokenBudget};
use super::loop_guard::LoopGuardState;
use super::request_log::RequestLog;
use super::server::{ModelPool, ModelPools};
use super::streaming::Usage;

/// One forwarded request's observability sample: TTFT in milliseconds (from
/// the request fully read to the first upstream response body byte) and an
/// optional tok/s (None when the generation wall time is not measurable).
#[derive(Clone, Copy)]
pub(super) struct RequestSample {
    pub(super) ttft_ms: u64,
    pub(super) tok_s: Option<f64>,
}

// ── The admin control surface (ODD gateway-control-dashboard T2, S7/S10) ──
//
// Additive, loopback-guarded POST endpoints on the existing proxy: set
// limits, restore defaults, unblock admission, and control the adaptive
// controller's pause. No new service, no new port, no credentials — the
// caller's `Authorization` is never read; the guard is the loopback peer
// itself. Every response reports the resulting effective state through the
// existing /stats field names (no new state store): the limiter's own
// `Stats` is the source of truth, read at response time.

/// The live aggregates behind GET /stats: counters plus a bounded recent
/// window of samples. Everything is in-memory and metadata-only — bodies,
/// headers and credentials never enter it.
pub(super) struct ProxyStats {
    requests_served: AtomicU64,
    errors: AtomicU64,
    /// Unified telemetry (ODD gateway-production-readiness T5, S7): every
    /// request that reaches the serving surface counts here, refusals
    /// included — the common `requests_total`. `/healthz` and `/stats` answer
    /// before it, the same deal the nan relay keeps for its admin endpoints.
    pub(super) requests_total: AtomicU64,
    /// Requests currently holding or waiting for a lease. The adapter exposes
    /// no occupancy read, so the proxy counts its own frames.
    pub(super) in_use: AtomicUsize,
    /// The limiter behind the `/stats` limiter snapshot (R7/R6 counters:
    /// admitted, shed, timed out, shadow-blocked, wait nanoseconds, head
    /// waiter age, kill-switch state). Read at snapshot time — including the
    /// LIVE effective `max_concurrent`/`rpm_limit` (S3/audit #3), the same
    /// source the admin responses use, so a runtime setter (`/admin/limits`,
    /// adaptive adaptation) is reflected immediately.
    limiter: Arc<RateLimiter>,
    /// The token budget behind /stats' `tokens` section, when enabled.
    token_budget: Option<Arc<TokenBudget>>,
    /// The config-declared per-model pools (ODD omlx-per-model-limits T2),
    /// when the proxy carries them. An absent or empty map keeps /stats
    /// byte-identical: no `models` section, and admission resolves every
    /// request to the default pool and budget above.
    model_pools: Option<Arc<ModelPools>>,
    /// Cumulative token totals (S3): what was actually served and settled,
    /// accumulated from the per-request usage block the proxy parses for the
    /// request log. They only move when the upstream usage block was
    /// parseable — the heuristic fallback has no usage to count.
    cumulative_prompt_tokens: AtomicU64,
    pub(super) cumulative_completion_tokens: AtomicU64,
    cumulative_reasoning_tokens: AtomicU64,
    cumulative_cached_tokens: AtomicU64,
    window: Mutex<VecDeque<RequestSample>>,
    /// The size of the bounded recent window (S4/T4 config drift): the
    /// default equals the historical literal, `serve.stats_window` replaces
    /// it. The deque is allocated at the default; a configured window
    /// evicts at the configured size regardless of the allocation hint.
    stats_window: usize,
    /// The adaptive overload controller (S4/T4), when opted in. `None`
    /// (the default) keeps the proxy byte-identical to a build without it:
    /// no sampling, no limit adaptation, no `adaptive` section in /stats.
    adaptive: Option<Arc<AdaptiveController>>,
    /// The loop guard (T2, S3/S4/S6), when opted in. `None` (the default)
    /// keeps the proxy byte-identical to a build without it: no signal
    /// evaluation, no action, no `loop_guard` section in /stats.
    pub(super) loop_guard: Option<Arc<LoopGuardState>>,
    /// The request log behind /stats' `request_log` section (S2), when one
    /// is attached. `None` (the default) keeps /stats byte-identical to a
    /// build without it: no section, no counters.
    request_log: Option<Arc<RequestLog>>,
    /// The aggregate in-flight request-body budget (S10/F10), when the
    /// proxy enforces one: every serving-surface body read takes its bytes
    /// from it, bounding concurrent body memory globally. `None` (the
    /// unit-test default) leaves body reads unbounded.
    body_budget: Option<Arc<BodyBudget>>,
    /// Retry decisions fired on forwarded requests (S3, ODD
    /// omlx-retry-backoff — nan's `UpstreamRetries`): each retryable
    /// upstream failure (a 5xx other than 501/505, or a transport failure)
    /// that triggered another attempt. It counts decisions, not client
    /// requests, so a request that retries twice moves it twice.
    pub(super) upstream_retries: AtomicU64,
    /// Requests answered with the proxy's own classified upstream-failure
    /// error because the retry budget was spent, or because the retry could
    /// not be re-acquired under the gates (S4 — nan's `RetryExhausted`). A
    /// spent budget on a retryable status answers the last upstream
    /// response instead; the counter records the exhaustion either way.
    pub(super) retry_exhausted: AtomicU64,
}

impl ProxyStats {
    pub(super) fn new(token_budget: Option<Arc<TokenBudget>>, limiter: Arc<RateLimiter>) -> Self {
        Self {
            requests_served: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            requests_total: AtomicU64::new(0),
            in_use: AtomicUsize::new(0),
            limiter,
            token_budget,
            model_pools: None,
            cumulative_prompt_tokens: AtomicU64::new(0),
            cumulative_completion_tokens: AtomicU64::new(0),
            cumulative_reasoning_tokens: AtomicU64::new(0),
            cumulative_cached_tokens: AtomicU64::new(0),
            window: Mutex::new(VecDeque::with_capacity(config::DEFAULT_STATS_WINDOW)),
            stats_window: config::DEFAULT_STATS_WINDOW,
            adaptive: None,
            loop_guard: None,
            request_log: None,
            body_budget: None,
            upstream_retries: AtomicU64::new(0),
            retry_exhausted: AtomicU64::new(0),
        }
    }

    /// Attach the adaptive overload controller (S4/T4). Additive: the
    /// snapshot gains an `adaptive` section only when a controller is
    /// attached; every pre-existing field keeps its own value.
    pub(super) fn with_adaptive(mut self, adaptive: Option<Arc<AdaptiveController>>) -> Self {
        self.adaptive = adaptive;
        self
    }

    /// Attach the loop guard (T2, S3/S4/S6). Additive: the snapshot gains a
    /// `loop_guard` section only when a guard is attached; every
    /// pre-existing field keeps its own value.
    pub(super) fn with_loop_guard(mut self, loop_guard: Option<Arc<LoopGuardState>>) -> Self {
        self.loop_guard = loop_guard;
        self
    }

    /// Attach the request log (S2). Additive: the snapshot gains a
    /// `request_log` section only when a log is attached; every
    /// pre-existing field keeps its own value.
    pub(super) fn with_request_log(mut self, request_log: Option<Arc<RequestLog>>) -> Self {
        self.request_log = request_log;
        self
    }

    /// Attach the aggregate in-flight body budget (S10/F10). Additive: the
    /// serving surface enforces it only when attached.
    pub(super) fn with_body_budget(mut self, body_budget: Arc<BodyBudget>) -> Self {
        self.body_budget = Some(body_budget);
        self
    }

    /// Attach the per-model pools (ODD omlx-per-model-limits T2).
    /// Additive: the snapshot gains a `models` section only when the map
    /// holds configured pools; an empty map keeps /stats byte-identical.
    pub(super) fn with_model_pools(mut self, model_pools: Arc<ModelPools>) -> Self {
        self.model_pools = Some(model_pools);
        self
    }

    /// The attached per-model pools (ODD omlx-per-model-limits T2), read
    /// per request frame: admission resolves the request's model id to its
    /// configured pool here, and the default pool serves every other id.
    pub(super) fn model_pools(&self) -> Option<&ModelPools> {
        self.model_pools.as_deref()
    }

    /// The attached body budget (S10/F10), read per request frame.
    pub(super) fn body_budget(&self) -> Option<&BodyBudget> {
        self.body_budget.as_deref()
    }

    /// Set the size of the bounded recent window (S4/T4 config drift):
    /// the default equals the historical literal, the configured value
    /// replaces it. At least 1; the layer refuses 0 before it gets here.
    pub(super) fn with_stats_window(mut self, stats_window: usize) -> Self {
        self.stats_window = stats_window;
        self
    }

    pub(super) fn served(&self) {
        self.requests_served.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Accumulate one settled request's usage into the cumulative token
    /// counters (S3): the same usage the request log row records, settled at
    /// the same point. A request without a parseable usage block counts
    /// nothing — the heuristic fallback has no usage to count.
    pub(super) fn record_usage(&self, usage: Option<Usage>) {
        let Some(usage) = usage else { return };
        self.cumulative_prompt_tokens
            .fetch_add(usage.prompt_tokens, Ordering::Relaxed);
        self.cumulative_completion_tokens
            .fetch_add(usage.completion_tokens, Ordering::Relaxed);
        self.cumulative_reasoning_tokens
            .fetch_add(usage.reasoning_tokens, Ordering::Relaxed);
        self.cumulative_cached_tokens
            .fetch_add(usage.cached_tokens, Ordering::Relaxed);
    }

    pub(super) fn record(&self, sample: RequestSample) {
        if let Ok(mut window) = self.window.lock() {
            if window.len() == self.stats_window {
                window.pop_front();
            }
            window.push_back(sample);
        }
    }

    pub(super) fn snapshot(&self) -> serde_json::Value {
        let window = self.window.lock().ok();
        let mut count = json!(0usize);
        let mut avg_ttft = serde_json::Value::Null;
        let mut min_ttft = serde_json::Value::Null;
        let mut avg_tok = serde_json::Value::Null;
        if let Some(window) = window.as_ref().filter(|window| !window.is_empty()) {
            count = json!(window.len());
            let sum: u64 = window.iter().map(|sample| sample.ttft_ms).sum();
            avg_ttft = json!((sum as f64 / window.len() as f64).round() as u64);
            min_ttft = json!(window
                .iter()
                .map(|sample| sample.ttft_ms)
                .min()
                .unwrap_or(0));
            let toks: Vec<f64> = window.iter().filter_map(|sample| sample.tok_s).collect();
            if !toks.is_empty() {
                avg_tok =
                    json!((toks.iter().sum::<f64>() / toks.len() as f64 * 100.0).round() / 100.0);
            }
        }
        // The limiter snapshot (R7/R6, S9): a point-in-time read of the
        // adapter counters. `enforced` reports the runtime kill switch
        // (`RateLimiter::is_enforced`), independent of the configured mode.
        let limiter_stats = self.limiter.stats();
        let mut value = json!({
            "requests_served": self.requests_served.load(Ordering::Relaxed),
            "errors": self.errors.load(Ordering::Relaxed),
            // The retry counters (S3/S4, ODD omlx-retry-backoff — nan's
            // metric names): additive, always present. `upstream_retries`
            // counts retry decisions fired; `retry_exhausted` counts the
            // requests whose retry budget was spent or whose re-acquire
            // failed under the gates.
            "upstream_retries": self.upstream_retries.load(Ordering::Relaxed),
            "retry_exhausted": self.retry_exhausted.load(Ordering::Relaxed),
            // The common metric names (unified telemetry, ODD T5/S7): the
            // same data the fields above report, under the names both proxies
            // share. Additive — nothing above is renamed or removed.
            "common": {
                "requests_total": self.requests_total.load(Ordering::Relaxed),
                "requests_failed_total": self.errors.load(Ordering::Relaxed),
                "requests_rejected_total": limiter_stats.shed_total + limiter_stats.timed_out_total,
            },
            "window": {
                "count": count,
                "avg_ttft_ms": avg_ttft,
                "min_ttft_ms": min_ttft,
                "avg_tok_s": avg_tok,
            },
            "limiter": {
                "in_use": self.in_use.load(Ordering::Relaxed),
                // S3 (audit #3): the LIVE effective concurrency from the
                // limiter snapshot — the same source the admin responses
                // use — not a value captured at construction. A runtime
                // setter (/admin/limits, adaptive adaptation) shows up here
                // immediately; the configured value stays in the startup
                // config, never in this key.
                "max_concurrent": limiter_stats.max_concurrent,
                "admitted_total": limiter_stats.admitted_total,
                "shed_total": limiter_stats.shed_total,
                "timed_out_total": limiter_stats.timed_out_total,
                "shadow_blocked_total": limiter_stats.shadow_blocked_total,
                "wait_nanos_total": limiter_stats.wait_nanos_total,
                "oldest_wait_ms": limiter_stats.oldest_wait.map(|wait| wait.as_millis() as u64),
                "enforced": self.limiter.is_enforced(),
                // Additive (S5): the effective RPM cap, the key the admin
                // responses already carry; null when RPM limiting is off.
                "rpm_limit": limiter_stats.rpm_limit,
            },
            "tokens": {
                "reserved": self.token_budget.as_ref().map_or(json!(0u64), |budget| json!(budget.reserved())),
                "max_tokens_per_minute": self.token_budget.as_ref().map_or(serde_json::Value::Null, |budget| json!(budget.max_tokens_per_minute)),
                // Cumulative token totals (S3): what was actually served,
                // accumulated from the settled per-request usage block —
                // never the reserved budget. Additive: the reservation
                // fields above keep their own values.
                "prompt_tokens_total": self.cumulative_prompt_tokens.load(Ordering::Relaxed),
                "completion_tokens_total": self.cumulative_completion_tokens.load(Ordering::Relaxed),
                "reasoning_tokens_total": self.cumulative_reasoning_tokens.load(Ordering::Relaxed),
                "cached_tokens_total": self.cumulative_cached_tokens.load(Ordering::Relaxed),
            },
        });
        // The per-model pools section (ODD omlx-per-model-limits T2):
        // additive, present only when a `models` map is configured — one
        // entry per configured model id carrying the same limiter fields
        // the top-level `limiter` section carries, read live from that
        // pool's own `Stats`, plus a `tokens` block when the model carries
        // its own budget. No map configured: byte-identical /stats.
        if let Some(pools) = &self.model_pools {
            if !pools.is_empty() {
                let mut models = serde_json::Map::new();
                for (model, pool) in pools.pools() {
                    let pool_stats = pool.limiter.stats();
                    let mut entry = json!({
                        "in_use": pool.in_use.load(Ordering::Relaxed),
                        "max_concurrent": pool_stats.max_concurrent,
                        "admitted_total": pool_stats.admitted_total,
                        "shed_total": pool_stats.shed_total,
                        "timed_out_total": pool_stats.timed_out_total,
                        "shadow_blocked_total": pool_stats.shadow_blocked_total,
                        "wait_nanos_total": pool_stats.wait_nanos_total,
                        "oldest_wait_ms": pool_stats
                            .oldest_wait
                            .map(|wait| wait.as_millis() as u64),
                        "enforced": pool.limiter.is_enforced(),
                        "rpm_limit": pool_stats.rpm_limit,
                    });
                    // The model's own budget, when its block named one; a
                    // model without a budget keeps the default budget and
                    // carries no `tokens` block here.
                    if let Some(budget) = &pool.budget {
                        entry["tokens"] = json!({
                            "reserved": budget.reserved(),
                            "max_tokens_per_minute": budget.max_tokens_per_minute,
                        });
                    }
                    models.insert(model.clone(), entry);
                }
                value["models"] = serde_json::Value::Object(models);
            }
        }
        // The adaptive section (S4/T4): additive, present only when the
        // controller is opted in. Disabled means byte-identical /stats.
        if let Some(controller) = &self.adaptive {
            value["adaptive"] = controller.snapshot_section();
        }
        // The loop-guard section (T2, S3/S4/S6): additive, present only
        // when the guard is opted in. Disabled means byte-identical /stats.
        if let Some(guard) = &self.loop_guard {
            value["loop_guard"] = guard.snapshot_section();
        }
        // The request-log health section (S2, S13): additive, present only
        // when a request log is attached. write_failures counts the lost
        // lines — failed appends plus the lines shed while rotation keeps
        // failing past the cap; rotation_failures counts the rotations the
        // logger could not complete — the absorbed ones (the line landed
        // through the existing file) and the shed ones (the line dropped to
        // keep the file bounded). A completed rotation is never counted,
        // even when the retired file's close fails.
        if let Some(log) = &self.request_log {
            value["request_log"] = json!({
                "write_failures": log.write_failures(),
                "rotation_failures": log.rotation_failures(),
            });
        }
        value
    }

    /// The effective state every admin response reports (S10): the same
    /// field names the `/stats` `limiter` section uses, but carrying the
    /// limiter's own effective limits — the source of truth after any
    /// setter call — plus the adaptive section when the controller is
    /// enabled. No new state store: every value is read from the limiter
    /// snapshot and the proxy's own counters at response time.
    ///
    /// ODD omlx-per-model-limits T2: `pool` is the affected pool — `None`
    /// is the default pool (today's behavior), and a configured model pool
    /// reports that pool's own live state (`in_use` from the pool's
    /// counter, the limits and counters from the pool's `Stats`). The
    /// adaptive section stays the controller's own state: it governs only
    /// the default pool (S6).
    pub(super) fn admin_effective_state(&self, pool: Option<&ModelPool>) -> serde_json::Value {
        let (limiter, in_use) = match pool {
            Some(pool) => (&*pool.limiter, pool.in_use.load(Ordering::Relaxed)),
            None => (&*self.limiter, self.in_use.load(Ordering::Relaxed)),
        };
        let limiter_stats = limiter.stats();
        let mut value = json!({
            "ok": true,
            "limiter": {
                "in_use": in_use,
                "max_concurrent": limiter_stats.max_concurrent,
                "admitted_total": limiter_stats.admitted_total,
                "shed_total": limiter_stats.shed_total,
                "timed_out_total": limiter_stats.timed_out_total,
                "shadow_blocked_total": limiter_stats.shadow_blocked_total,
                "wait_nanos_total": limiter_stats.wait_nanos_total,
                "oldest_wait_ms": limiter_stats
                    .oldest_wait
                    .map(|wait| wait.as_millis() as u64),
                "enforced": limiter.is_enforced(),
                "rpm_limit": limiter_stats.rpm_limit,
            },
        });
        if let Some(controller) = &self.adaptive {
            value["adaptive"] = controller.snapshot_section();
        }
        value
    }
}

// ── The loop guard (T2, S3/S4/S6) ────────────────────────────────────────
//
// The opt-in loop-detection runtime embedded in the proxy: the configured
// `LoopPolicy` from the `loop-guard` crate, the bounded signal history the
// detectors evaluate against, and the observability counters behind the
// /stats `loop_guard` section. No new service, no new thread: every
// evaluation runs on the serving thread, before the lease, so a stop
// refuses the admission without a slot and without the upstream.
//
// The signals come only from data the proxy already has — the request line
// and an optional client-declared tool-signature header, the proxy-observed
// turn/tool counters and the documented chars/4 body estimate. Conversation
// contents are never parsed (S5): unknown fields stay `None`, never 0.

/// Decrements the in-flight counter when the request frame ends, on every
/// path (success, 502, mid-stream failure).
pub(super) struct InUseGuard<'a>(pub(super) &'a AtomicUsize);

impl Drop for InUseGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Completion tokens per second for one forwarded request: the usage block
/// when the upstream sent one, else the documented approximation of four
/// bytes per token over the response body. The generation wall time is the
/// first body byte to the last body byte; a single-chunk answer has no
/// measurable rate, so the sample carries None.
pub(super) fn tok_s_of(
    usage: Option<Usage>,
    body_bytes: u64,
    first_chunk: Option<Instant>,
    last_chunk: Option<Instant>,
) -> Option<f64> {
    let tokens = match usage {
        Some(usage) => usage.completion_tokens,
        None => heuristic_tokens(body_bytes),
    };
    if tokens == 0 {
        return None;
    }
    let (first, last) = first_chunk.zip(last_chunk)?;
    let seconds = last.duration_since(first).as_secs_f64();
    if seconds <= 0.0 {
        return None;
    }
    Some(tokens as f64 / seconds)
}

/// Approximate tokens for a body without a usage block: ~4 bytes per token.
/// Crude by design — it is a floor for live degradation watching, not a
/// billing number; the upstream usage block always wins when present.
pub(super) fn heuristic_tokens(body_bytes: u64) -> u64 {
    body_bytes / 4
}

/// Current time as UTC RFC3339 with microsecond precision
/// (`2026-02-10T12:34:56.123456Z`), computed from the epoch without spawning
/// `date`. The fraction is fixed-width (6 digits, always present): two
/// identical requests in the same second emit different log bytes, so a
/// consumer that dedupes by line hash (`omlx-proxy:<FNV-1a64(line)>`) never
/// drops a row (audit #2).
pub(super) fn utc_rfc3339(now: SystemTime) -> String {
    let epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = epoch.as_secs();
    let micros = epoch.subsec_micros();
    let (year, month, day) = civil_from_days((secs / 86400) as i64);
    let rem = secs % 86400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{micros:06}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since the Unix epoch to a civil (year, month, day) — Howard Hinnant's
/// `civil_from_days`.
pub(super) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Backpressure hints carried on every response that reached the limiter:
/// how long the request blocked in admission — the token budget, then the
/// lease (the same wait_time_ms the request log records; 0 when it did not
/// queue) and the limiter's occupancy. An agent reads them to tell "queued
/// behind you" from "server slow" and adapt (back off, reorder) instead of
/// timing out blindly.
pub(super) fn backpressure_headers(
    wait_time_ms: u64,
    stats: &ProxyStats,
    limiter: &RateLimiter,
    model_pool: Option<&ModelPool>,
) -> Vec<(&'static str, String)> {
    // S3 (audit #3): the LIVE effective max from the limiter snapshot —
    // not a value captured at construction. ODD omlx-per-model-limits
    // T2 (R2-001): `limiter` is the pool the request resolved to, and the
    // in_use half is that pool's OWN live counter — the same value
    // /stats `models.<model>.in_use` reports — never the default pool's
    // global counter: the pair can never contradict /stats nor exceed the
    // resolved pool's cap. `None` is the default pool (today's behavior).
    let in_use = match model_pool {
        Some(pool) => pool.in_use.load(Ordering::Relaxed),
        None => stats.in_use.load(Ordering::Relaxed),
    };
    vec![
        ("X-Omlx-Queue-Wait-Ms", wait_time_ms.to_string()),
        (
            "X-Omlx-Limiter-In-Use",
            format!("{in_use}/{}", limiter.stats().max_concurrent),
        ),
    ]
}

/// The IETF draft-12 structured rate-limit headers (R5/S8), emitted on
/// proxied responses and on the proxy's own refusals whenever the adapter
/// has a RPM policy:
///
/// - `RateLimit-Policy: "omlx-rpm";q=<limit>;w=<window seconds>` — the
///   policy name, the budget of units per window and its length;
/// - `RateLimit: "omlx-rpm";r=<remaining>;t=<seconds until reset>` — the
///   budget left and the time until the earliest grant leaves the window
///   (`t = 0` when the window holds no grant).
///
/// Integer seconds, rounded up ([`ceil_seconds`]); the values are ASCII and
/// quoted per Structured Fields. Empty when RPM limiting is off — then there
/// is no policy to report. `/healthz` and `/stats` answer locally,
/// unthrottled, and never carry them.
pub(super) fn rate_limit_headers(limiter: &RateLimiter) -> Vec<(&'static str, String)> {
    let Some(snapshot) = limiter.rate_limit_snapshot() else {
        return Vec::new();
    };
    vec![
        (
            "RateLimit-Policy",
            format!(
                "\"omlx-rpm\";q={};w={}",
                snapshot.limit,
                ceil_seconds(snapshot.window)
            ),
        ),
        (
            "RateLimit",
            format!(
                "\"omlx-rpm\";r={};t={}",
                snapshot.remaining,
                snapshot.reset_after.map(ceil_seconds).unwrap_or(0)
            ),
        ),
    ]
}

/// Integer seconds, rounded up: a partial second still costs a whole one
/// (the reset edge of a grant recorded a moment ago reports the full window).
pub(super) fn ceil_seconds(duration: Duration) -> u64 {
    let secs = duration.as_secs();
    if duration.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs
    }
}
