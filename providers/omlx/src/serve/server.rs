//! The serve entry: argument parsing, startup wiring, the connection
//! accept loop, per-connection dispatch and routing, the connection bound
//! and the proxy's own JSON answers.

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::{self, Config};
use crate::http::{self, Request};
use jai_inference_rate_limiter_adapter::RateLimiter;
use loop_guard::LoopAction;

use super::adaptive::{resolve_sampler_bin, AdaptiveController, OSMonitorSampler, SystemClock};
use super::admin::handle_admin;
use super::admission::{
    drain_announced_body, parsed_estimate, read_request_body, validate_request_line, BodyBudget,
    TokenAdmission, TokenBudget,
};
use super::forward::{
    acquire_lease, backoff_delay, passthrough_headers, retry_after_wait, retry_transport_failure,
    retryable_upstream_status, valid_idempotency_key, wait_for_retry,
};
use super::loop_guard::{loop_guard_signal, LoopGuardState};
use super::request_log::{model_of_value, request_log_row, resolve_request_log_path, RequestLog};
use super::streaming::{usage_from_segments, FlushWriter, TailRing};
use super::telemetry::{
    backpressure_headers, heuristic_tokens, rate_limit_headers, tok_s_of, InUseGuard, ProxyStats,
    RequestSample,
};

/// The finite client-write bound (S11/F8, ODD resilience-efficiency-2 T8):
/// how long one forwarded chunk may take to write to a serving client before
/// the request is interrupted. Per chunk write, never per stream: a
/// legitimately slow answer whose chunks each write promptly is unaffected;
/// a client that stopped reading holds the thread, the lease and the
/// reservation for at most this long, then the request is interrupted and its
/// usage/v1 row lands. S11 names no configurability for this bound (unlike
/// S9/S10), so it is a documented constant, not a config key. The forwarding
/// writer enforces it tightly per chunk — see [`FlushWriter`].
pub(super) const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// The idle-watch poll interval (ODD omlx-cancellation T1, S4/S5): how
/// often the upstream read retries while the upstream is idle, and how
/// often the client-disconnect probe is polled. A client disconnect (FIN or
/// RST) is noticed within one interval — bounded latency well below
/// `config::READ_TIMEOUT` — without a second thread, without a dependency
/// and without depending on the upstream producing another byte.
pub(super) const UPSTREAM_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The client-socket probe's read timeout: the probe's `peek` must return
/// promptly when the client is alive and idle, so it never blocks the
/// forwarding thread. One millisecond — the probe rides the same poll
/// interval's slack.
pub(super) const CLIENT_PROBE_TIMEOUT: Duration = Duration::from_millis(1);

pub(super) const USAGE: &str = "\
usage: omlx-client serve [--port N] [--request-log PATH]

    --port <N>           port to listen on (default: 8082, config serve.port);
                         1-65535, not 0
    --request-log <PATH> append one JSON line per request the proxy
                         answers — forwarded requests, interrupted streams,
                         admission refusals and dead-upstream 502s included
                         (a usage/v1 record):
                         ts, model, status, wait_time_ms,
                         prompt/completion tokens, cached_tokens and
                         reasoning_tokens when the upstream usage block is
                         parseable, plus usage_seen (false when no usage
                         block was seen — the token keys then stay absent,
                         never zero). An interrupted stream's row carries
                         the status the wire already carried. Default:
                         ~/.omlx/omlx-requests.jsonl.
                         Bodies, headers and credentials are never logged;
                         the log is bounded: it rotates at 64 MiB to
                         <PATH>.1 (nan's usage-log discipline — a rotation
                         that cannot complete keeps the log writable through
                         the existing file and retries; while rotation keeps
                         failing the log sheds lines instead of growing past
                         the cap, counted). A failed append never breaks
                         serving: it warns once per failure episode and
                         counts on /stats (request_log).
    -h, --help

Sits between an OpenAI-compatible client and the OMLX server: every
request is forwarded to the configured base URL with this binary's
credentials, and streaming answers pass through unchanged. Request
bodies are forwarded byte for byte — the proxy never rewrites history,
so the OMLX server's prefix cache stays intact. Concurrency, RPM and
 token limits come from `limits` in the config or OMLX_LIMITS_JSON
(default: max_concurrent 16, no RPM cap, no token cap, slot_ttl
600s); a request beyond the limit waits (backpressure) instead of
failing. A `models` map under `limits` gives configured model ids their
own pools — concurrency, RPM, token budget and waiter bound — resolved
from the request's model id before admission; a model id absent from the
map uses the default pool, and with no map configured the proxy is
byte-identical. An opt-in `adaptive` block in the same limits object turns on
the adaptive overload controller (default off — byte-identical
behavior without it): EWMA-smoothed pressure signals (OS_monitor
GPU/VRAM/memory, limiter occupancy and queue, token throughput) adapt
the effective concurrency and RPM within a floor/ceiling band around
the configured limits (additive-increase/multiplicative-decrease), and
sustained extreme pressure pauses admissions by flooring the limits —
never by flipping the enforcement kill switch. The control loop has no
thread of its own: it runs on each admission and each /stats scrape,
gated by `adaptive.interval_secs`. /stats gains an `adaptive` section
(pressure score, effective limits, pause state, sampler health) when it is
enabled. An optional max_tokens_per_minute adds token-aware admission:
every request reserves its estimate (body chars/4 plus max_tokens,
else a 1024 fallback) against a sliding one-minute budget before
taking a lease, and settles the real usage when the answer completes,
so a 40K-token context turn cannot starve 30-token tool pings.
The proxy mechanics are config keys, not literals: the request-body cap,
the response tail, the /stats window, the completion reserve and the
token window/poll live under `serve` in the config file or
OMLX_SERVE_JSON, and the controller's tunables (sampler timeout, signal
weights, reference points) under `limits.adaptive` in the config file or
OMLX_LIMITS_JSON. The defaults are the values stated above, so an
unconfigured proxy behaves identically; a set-but-invalid value on any
new key is refused at startup naming the key.
`serve.max_connections` (config file or OMLX_SERVE_JSON, default 256;
`0` opts out) bounds the concurrent connections the proxy accepts: beyond
it a connection is answered 503 in the overload shape instead of spawning
another thread; the finite default covers the parked waiters, the active
admissions and the admin surface with headroom, and `0` keeps the
unbounded one-thread-per-connection behaviour. Admission waits and body
memory are finite by default (S9/S10): the parked waiter queue caps at
`limits.max_waiters` — unset is this layer's \"unconfigured\" marker and the proxy applies the finite
default of 128 parked waiters, shedding a caller beyond a full queue with
503 + `Retry-After: 1` — and a blocked token admission gives up at the
`serve.token_wait_secs` deadline (default 30 s), admitted unreserved
exactly like the never-fit case. Every serving-surface body read takes its
bytes from the `serve.max_inflight_body_bytes` aggregate (default 256 MiB —
four concurrent bodies at the 64 MiB cap); a take the aggregate cannot
cover is refused 503 before a byte is read, and the admin surface is
exempt. A request within the caps behaves exactly as before.
/healthz answers locally, unthrottled. /stats answers locally
the same way
with live observability: requests served, errors, TTFT (ms from the
request fully read to the first upstream response body byte) and
tok/s over the last 64 forwarded requests, plus the limiter
snapshot (in_use/max_concurrent, the adapter counters — admitted,
shed, timed out, shadow-blocked, wait nanos, oldest wait ms — and
the kill-switch state), the token reservation
(reserved/max_tokens_per_minute), the cumulative token totals
(prompt_tokens_total, completion_tokens_total,
reasoning_tokens_total, cached_tokens_total — the tokens actually
served, accumulated from the settled per-request usage block) and
the common metric section
(requests_total, requests_failed_total, requests_rejected_total —
the unified-telemetry names both proxies share) plus, when a request
log is attached, the request-log health counters
(request_log.write_failures, request_log.rotation_failures).
Bodies are never exposed.

Every response that reached the limiter carries two backpressure headers:
`X-Omlx-Queue-Wait-Ms` (milliseconds the request blocked in admission —
token budget, then lease; 0 when it did not queue) and
`X-Omlx-Limiter-In-Use`
(in_use/max_concurrent), so a client can tell 'queued behind you' from
'server slow' and adapt instead of timing out blindly.

Whenever the adapter has a RPM policy, every response this proxy emits
itself — proxied answers (including the 502 for a failed proxying) and its
own refusals — also carries the IETF draft-12 structured headers
`RateLimit-Policy: \"omlx-rpm\";q=<limit>;w=<window seconds>` and
`RateLimit: \"omlx-rpm\";r=<remaining>;t=<seconds until reset, 0 when the
window holds no grant>` (integer seconds, ceil for t). They are absent
when RPM limiting is off; /healthz and /stats never carry them.

The client must use the same path prefix as the upstream base URL.

Loopback-guarded admin control endpoints (POST, local: no lease, no
upstream, no credentials, never counted in requests_total):
/admin/limits sets max_concurrent and/or max_requests_per_minute, on
the default pool or — with an optional `model` field naming a
configured model — on that model's pool; /admin/limits/reset restores
the configured defaults (the model's, for a model pool) and clears any
adaptive override (the default pool only); /admin/admission/unblock raises the effective
concurrency (caller-supplied or the configured ceiling), which wakes
parked waiters; /admin/adaptive/pause and /admin/adaptive/resume hold
and release the adaptive controller's floor (enabled controllers only).
Every response reports the resulting effective state.
";

// The serve mechanics (S4/T4 config drift): the body cap, the response
// tail, the /stats window, the completion reserve and the token timings
// live in `serve` in the config file or `OMLX_SERVE_JSON`
// (`config::ServeConfig`); the adaptive controller's tunables live in the
// `limits.adaptive` block. The defaults equal the historical literals, so
// an unconfigured proxy behaves byte-identically.

pub fn run(args: &[String]) -> Result<(), String> {
    let mut port: Option<u16> = None;
    let mut request_log_path: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--port" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--port needs a value".to_string())?;
                port = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|port| *port > 0)
                        .ok_or_else(|| {
                            format!("--port expects a number between 1 and 65535, got {value:?}")
                        })?,
                );
                index += 1;
            }
            "--request-log" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "--request-log needs a value".to_string())?;
                request_log_path = Some(value.clone());
                index += 1;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown flag {other}\n{USAGE}")),
        }
        index += 1;
    }

    let config = Arc::new(config::resolve()?);
    // CLI flags beat the config chain; the config chain beats the defaults.
    let port = port.unwrap_or(config.serve.port);
    // The limiter validates its configuration up front: degenerate limits
    // (e.g. `max_concurrent` of 0) surface as an actionable startup failure
    // naming the key and its accepted range, never a panic at startup. The
    // waiter bound is applied here (S9/F3): the config layer's `None` means
    // "unconfigured", and the proxy bounds its parked queue at the finite
    // default so a flood or a disconnect can never park unbounded threads.
    let limiter = Arc::new(RateLimiter::new(
        effective_adapter_config(&config)
            .map_err(|err| format!("cannot start the proxy: {err}"))?,
    ));
    // Token-aware admission is opt-in: a budget only exists when the limits
    // name one (OMLX_LIMITS_JSON > config file > default disabled). The
    // window, the re-check poll and the wait deadline are configured under
    // `serve` (S4/T4, S9/F3).
    let token_budget = config.limits.max_tokens_per_minute.map(|max| {
        Arc::new(
            TokenBudget::new(max)
                .with_timings(config.serve.token_window, config.serve.token_poll)
                .with_wait_deadline(config.serve.token_wait),
        )
    });
    // The per-model pools (ODD omlx-per-model-limits T2): one pool per
    // configured model id, built at startup from `limits.models` — the
    // config-declared set (L2), never minted from a request body. An empty
    // map (no `models` configured) keeps the proxy byte-identical: every
    // request resolves to the default pool and budget above.
    let model_pools = Arc::new(
        ModelPools::build(&config).map_err(|err| format!("cannot start the proxy: {err}"))?,
    );
    // The request log is best effort: a path that cannot be opened warns and
    // disables the log, it never keeps the proxy from serving. Without
    // `--request-log` the durable default applies (S2b): the usage/v1 source
    // exists at ~/.omlx/omlx-requests.jsonl without configuration.
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let request_log_path = resolve_request_log_path(request_log_path.as_deref(), home.as_deref());
    // The parent directory is created at runtime only, when logging is
    // enabled — never at build or test time. Best effort: a failure surfaces
    // as the open warning below, never a startup error.
    if let Some(path) = &request_log_path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let request_log = match &request_log_path {
        Some(path) => match RequestLog::open(path) {
            Ok(log) => Some(Arc::new(log)),
            Err(err) => {
                eprintln!("omlx-client: {err}; continuing without a request log");
                None
            }
        },
        None => None,
    };
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|err| format!("cannot listen on 127.0.0.1:{port}: {err}"))?;
    // The adaptive overload controller (S4/T4) is opt-in: disabled by
    // default, the proxy behaves byte-identically to a build without it.
    // When enabled, a degenerate adaptive configuration is a startup
    // failure naming the offending key, like the limiter's own validation.
    let adaptive = if config.limits.adaptive.enabled {
        config
            .limits
            .adaptive
            .validate()
            .map_err(|err| format!("cannot start the proxy: {err}"))?;
        eprintln!(
            "omlx-client: adaptive overload control enabled (interval {}s, band {}%-{}% of the configured limits)",
            config.limits.adaptive.interval_secs,
            config.limits.adaptive.floor_percent,
            config.limits.adaptive.ceiling_percent
        );
        // The sampler binary is explicit or absent (advisory R1-002): no
        // machine-specific default. An absent binary is not a startup
        // error — the sampler reports unknown and the controller stays
        // inert, which the startup line and /stats both make visible.
        let sampler_bin = resolve_sampler_bin(config.limits.adaptive.sampler_bin.clone());
        if sampler_bin.is_none() {
            eprintln!(
                "omlx-client: adaptive overload control has no sampler binary (set adaptive.sampler_bin or OMLX_OS_MONITOR_BIN); the controller stays inert until one is configured"
            );
        }
        Some(Arc::new(AdaptiveController::new(
            &config.limits.adaptive,
            Arc::new(
                OSMonitorSampler::new(sampler_bin).with_timeout(Duration::from_secs(
                    config.limits.adaptive.sampler_timeout_secs,
                )),
            ),
            Arc::new(SystemClock),
            Arc::clone(&limiter),
        )))
    } else {
        None
    };
    // The loop guard (T2, S3/S4) is opt-in: disabled by default, the proxy
    // behaves byte-identically to a build without it. When enabled, the
    // configured policy is built here; decide_limits already refused an
    // invalid enabled config, so the build cannot fail in practice — the
    // error is a defensive backstop, never a path.
    let loop_guard = if config.limits.loop_guard.enabled {
        let policy = config
            .limits
            .loop_guard
            .try_policy()
            .map_err(|err| format!("cannot start the proxy: {err}"))?;
        eprintln!(
            "omlx-client: loop guard enabled (provider {}, {} detector(s))",
            policy.provider(),
            policy.detector_count()
        );
        Some(Arc::new(LoopGuardState::new(
            policy,
            config.limits.loop_guard.require_tool_signature,
        )))
    } else {
        None
    };
    // The aggregate in-flight body budget (S10/F10) is attached here: every
    // serving-surface body read takes its bytes from it, so concurrent
    // large bodies cannot exhaust memory. The admin surface is exempt.
    let stats = Arc::new(
        ProxyStats::new(token_budget.clone(), Arc::clone(&limiter))
            .with_stats_window(config.serve.stats_window)
            .with_adaptive(adaptive.clone())
            .with_loop_guard(loop_guard)
            .with_request_log(request_log.clone())
            .with_body_budget(Arc::new(BodyBudget::new(
                config.serve.max_inflight_body_bytes,
            )))
            .with_model_pools(model_pools),
    );
    // The connection bound: finite by default (S1, ODD
    // audit-consolidation-4 T1) — connections beyond the limit are refused
    // with 503 instead of spawning unbounded threads. Only the explicit
    // `0` opt-out (`None`) keeps the historical unbounded behaviour.
    let gate = config
        .serve
        .max_connections
        .map(|max| Arc::new(ConnGate::new(max)));
    // The per-limit notes are built before the line so no `format!` nests
    // inside the `eprintln!` arguments (clippy::format_in_format_args); the
    // rendered line is byte-identical.
    let rpm_note = config
        .limits
        .max_requests_per_minute
        .map_or(String::new(), |rpm| format!(", max {rpm} requests/min"));
    let tpm_note = config
        .limits
        .max_tokens_per_minute
        .map_or(String::new(), |tpm| format!(", max {tpm} tokens/min"));
    // The bound is finite by default, so the note always renders; only the
    // explicit `0` opt-out leaves the proxy unbounded, and the line says so.
    let conn_note = config
        .serve
        .max_connections
        .map_or(String::from(", connections unbounded"), |max| {
            format!(", max {max} connections")
        });
    let waiters_note = format!(
        ", max {} parked waiters",
        config
            .limits
            .max_waiters
            .unwrap_or(config::DEFAULT_MAX_WAITERS)
    );
    eprintln!(
        "omlx-client: proxying http://127.0.0.1:{port} -> {} (max {} concurrent{}{}{}{})",
        config.base_url, config.limits.max_concurrent, rpm_note, tpm_note, conn_note, waiters_note
    );

    // One thread per connection: requests are long-lived streams, and the
    // upstream half of each one blocks for the whole generation. The rate
    // limiter bounds how many of them touch the upstream at once, and
    // `serve.max_connections` bounds the threads themselves (finite by
    // default; the `0` opt-out keeps them unbounded).
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let config = Arc::clone(&config);
        let limiter = Arc::clone(&limiter);
        let stats = Arc::clone(&stats);
        let request_log = request_log.clone();
        let token_budget = token_budget.clone();
        let adaptive = adaptive.clone();
        let mut stream = stream;
        // Connection bound: beyond the limit the proxy answers 503 in its
        // existing overload shape and closes, without spawning a thread.
        let guard = match &gate {
            None => None,
            Some(gate) => match gate.try_enter() {
                None => {
                    let message = format!(
                        "too many concurrent connections (limit {}); retry shortly",
                        gate.max
                    );
                    let mut headers = backpressure_headers(0, &stats, &limiter, None);
                    headers.extend(rate_limit_headers(&limiter));
                    let _ = write_json_headers(
                        &mut stream,
                        503,
                        &json!({"error": {"message": message}}),
                        &headers,
                    );
                    continue;
                }
                Some(guard) => Some(guard),
            },
        };
        std::thread::spawn(move || {
            let _guard = guard;
            handle(
                stream,
                &config,
                &limiter,
                request_log.as_deref(),
                &stats,
                token_budget.as_deref(),
                adaptive.as_deref(),
            )
        });
    }
    Ok(())
}

pub(super) fn handle(
    mut client: TcpStream,
    config: &Config,
    limiter: &RateLimiter,
    request_log: Option<&RequestLog>,
    stats: &ProxyStats,
    token_budget: Option<&TokenBudget>,
    adaptive: Option<&AdaptiveController>,
) {
    if let Err(err) = route(
        &mut client,
        config,
        limiter,
        request_log,
        stats,
        token_budget,
        adaptive,
    ) {
        eprintln!("omlx-client: {err}");
    }
}

pub(super) fn route(
    client: &mut TcpStream,
    config: &Config,
    limiter: &RateLimiter,
    request_log: Option<&RequestLog>,
    stats: &ProxyStats,
    token_budget: Option<&TokenBudget>,
    adaptive: Option<&AdaptiveController>,
) -> Result<(), String> {
    // S2 (B2): the dedicated inbound header deadline bounds the wait for
    // the client's request head — a client that trickles its head holds a
    // serving thread for at most this long, then the proxy answers 408 and
    // closes. Default 60 s (mirrors nan's response-header default),
    // configurable via `serve.header_timeout_secs`. The body keeps the
    // `read_timeout` bound (S7: finite by default, 30 s; `0` is the
    // explicit opt-out back to unbounded), restored right after the head so
    // the deadline never leaks into the body read.
    let _ = client.set_read_timeout(Some(config.serve.header_timeout));
    // S11 (F8): bound the client write the same way — a client that stops
    // reading while the proxy forwards a stream must not hold the serving
    // thread, the lease and the reservation forever. The bound is per write
    // call, never per stream: a legitimately slow answer whose chunks each
    // write promptly is unaffected; a stalled client is interrupted at the
    // bound and its request lands in the request log (below).
    let _ = client.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let mut reader = BufReader::new(
        client
            .try_clone()
            .map_err(|err| format!("cannot use the connection: {err}"))?,
    );
    let head = match http::read_request_head(&mut reader) {
        Ok(head) => head,
        // The socket read timeout surfaces as `TimedOut` or — on macOS and
        // Linux, where `SO_RCVTIMEO` expiry arrives as EAGAIN — as
        // `WouldBlock`; both are the header deadline firing.
        Err(err)
            if err.kind() == std::io::ErrorKind::TimedOut
                || err.kind() == std::io::ErrorKind::WouldBlock =>
        {
            // The header deadline fired: answer 408 in the proxy's existing
            // error shape and close. No lease was taken and nothing went
            // upstream.
            let message = format!(
                "client did not send its request head within {} seconds",
                config.serve.header_timeout.as_secs()
            );
            let _ = write_json_headers(
                client,
                408,
                &json!({"error": {"message": message}}),
                &rate_limit_headers(limiter),
            );
            return Err(message);
        }
        Err(err) => return Err(format!("reading the request head: {err}")),
    };
    // The body read keeps the `read_timeout` bound (S7, ODD
    // jai-inference-audit-2026-12-20 T6): finite by default (30 s), so a
    // client that stalls mid-body is shed within the bound instead of
    // holding the serving thread forever — the historical unbounded default
    // is the defect the audit named. `0` is the explicit opt-out back to
    // "wait indefinitely". The header deadline must not leak into the body
    // read, and the body bound must not leave the serving socket unbounded
    // by default.
    match config.serve.read_timeout {
        Some(timeout) => {
            let _ = client.set_read_timeout(Some(timeout));
        }
        None => {
            let _ = client.set_read_timeout(None);
        }
    }
    // Request-line hygiene first: a target carrying control bytes or spaces
    // could inject headers into the upstream request line. A rejected request
    // answers 400 before any body is read, any lease taken and anything is
    // sent upstream.
    if let Err(message) = validate_request_line(&head.method, &head.path) {
        let _ = write_json_headers(
            client,
            400,
            &json!({"error": {"message": message}}),
            &rate_limit_headers(limiter),
        );
        return Err(message);
    }
    let bare_path = head.path.split('?').next().unwrap_or("").to_string();

    // Health is the proxy's own endpoint: it answers locally, unthrottled,
    // without touching the upstream or acquiring a slot.
    if bare_path == "/healthz" {
        return write_json(client, 200, &json!({"ok": true}));
    }

    // Live observability: the same deal as /healthz — local, unthrottled,
    // no lease. Aggregates only; bodies and credentials never appear here.
    if bare_path == "/stats" {
        // The control loop's second trigger: every /stats scrape runs a
        // gated tick (interval + non-blocking claim), so an otherwise idle
        // proxy still adapts as long as something watches /stats.
        if let Some(controller) = adaptive {
            controller.tick(stats);
        }
        return write_json(client, 200, &stats.snapshot());
    }

    // Admin control surface (ODD gateway-control-dashboard T2, S7/S10):
    // additive, loopback-guarded, local control operations — no lease, no
    // upstream, no credentials, and it never counts toward the serving
    // surface `requests_total` (the same deal /healthz and /stats keep).
    // Every /admin path answers here; none is ever proxied upstream.
    if bare_path.starts_with("/admin") {
        return handle_admin(client, &mut reader, &head, config, limiter, stats, adaptive);
    }

    // Unified telemetry (ODD T5, S7): every request that reaches the serving
    // surface counts toward the common requests_total, refusals included.
    stats.requests_total.fetch_add(1, Ordering::Relaxed);

    // The control loop's first trigger: every admission runs a gated tick
    // (interval + non-blocking claim) BEFORE the lease, so the controller
    // acts proactively on the next admission rather than after overload.
    if let Some(controller) = adaptive {
        controller.tick(stats);
    }

    // S10 (F10): the body read takes its bytes from the aggregate in-flight
    // budget; the guard holds them until this frame ends, on every path. A
    // take the budget cannot cover is refused 503 here, before a byte is
    // read.
    let (body, _body_guard) = match read_request_body(
        &mut reader,
        &head,
        config.serve.max_body_bytes,
        config.serve.read_timeout,
        stats.body_budget(),
    ) {
        Ok(Some((bytes, guard))) => (Some(bytes), guard),
        Ok(None) => (None, None),
        Err(failure) => {
            // S5: the refusal closes with the announced body unread — drain
            // it (bounded) first so the close is a clean FIN and the client
            // receives this well-formed refusal instead of an RST-truncated
            // empty one.
            drain_announced_body(&mut reader, &head);
            let _ = write_json_headers(
                client,
                failure.0,
                &json!({"error": {"message": failure.1}}),
                &rate_limit_headers(limiter),
            );
            return Err(failure.1);
        }
    };

    // The client-disconnect probe (ODD omlx-cancellation T1, S4/S5): a
    // non-consuming `peek` on the request reader's socket clone, polled by
    // the idle watch while the forwarding thread waits for the upstream —
    // the response-head wait included. FIN or RST fails the upstream wait at
    // once: the upstream connection closes and the lease and the reservation
    // settle at that moment — bounded by `UPSTREAM_POLL_INTERVAL`, well
    // below `config::READ_TIMEOUT`, and never dependent on the upstream
    // producing another byte. The probe never consumes: unread client bytes
    // stay out of the stream, and a live idle client (WouldBlock) keeps the
    // wait going under the historical read-timeout budget. One thread owns
    // both sockets: the probe is race-free by construction.
    let probe = reader.into_inner();
    let _ = probe.set_read_timeout(Some(CLIENT_PROBE_TIMEOUT));
    let mut client_left = false;
    let mut disconnected = || {
        if client_left {
            return true;
        }
        let mut byte = [0u8; 1];
        match probe.peek(&mut byte) {
            // FIN with nothing buffered: the client will send no more.
            Ok(0) => client_left = true,
            // Unread bytes: not a disconnect — they stay out of the stream.
            Ok(_) => {}
            // Idle probe: the client is alive.
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            // RST or any other socket error: the client is gone.
            Err(_) => client_left = true,
        }
        client_left
    };

    // S6: one parse per request path — the model name and the token estimate
    // both read from this one parse of the body. An unparseable body has no
    // parse: the model stays unknown (no model key in the log row) and the
    // token estimate falls back to the chars/4 scan, exactly as before.
    let parsed: Option<serde_json::Value> = body
        .as_deref()
        .and_then(|body| serde_json::from_slice(body).ok());
    // The model id is read once here and reused for the request log below.
    // The proxy applies no model-specific context logic (ODD
    // jai-inference-audit-2026-12-20 S2): the body is forwarded byte for
    // byte and OMLX enforces its own context limit internally.
    let model = model_of_value(parsed.as_ref());
    // Per-model pools (ODD omlx-per-model-limits T2): the model id is
    // parsed before any admission decision, so the pool resolves here — a
    // configured model runs on its own pool (its limiter and, when its
    // block names a token budget, that budget), while every other model
    // (absent, unknown or unlisted) keeps the default pool and budget
    // (S3). The map is config-declared: a request can never mint a pool.
    let model_pool = stats
        .model_pools()
        .and_then(|pools| model.as_deref().and_then(|model| pools.pool_for(model)));
    let limiter = model_pool.map_or(limiter, |pool| &*pool.limiter);
    let token_budget = model_pool
        .and_then(|pool| pool.budget.as_deref())
        .or(token_budget);
    // S6: the token reservation estimate reads the same one parse, so the
    // budget honours the request as sent.
    let reservation_estimate = parsed_estimate(
        body.as_deref(),
        parsed.as_ref(),
        config.serve.default_completion_reserve,
    );

    // The loop guard (T2, S3/S4): opt-in, evaluated before the lease so a
    // stop refuses the admission without a slot and without the upstream.
    // Observe changes nothing; Inject rides an additive response header on
    // the proxied answer (the body is never rewritten — the client adapter
    // decides how to deliver the break prompt); Stop refuses with 409 and
    // the reason. Disabled (the default) means this block never runs and
    // the proxy behaves byte-identically to a build without it.
    let mut loop_guard_inject = false;
    if let Some(guard) = &stats.loop_guard {
        let signal = loop_guard_signal(guard, &head, &bare_path, body.as_deref());
        let history = guard.history_snapshot();
        let verdict = guard.policy.evaluate(&signal, &history);
        guard.record(signal, &verdict);
        match &verdict.action {
            LoopAction::Observe => {}
            LoopAction::Inject { .. } => loop_guard_inject = true,
            LoopAction::Stop { reason } => {
                let mut headers = vec![("X-Omlx-Loop-Guard", "stop".to_string())];
                headers.extend(rate_limit_headers(limiter));
                let _ = write_json_headers(
                    client,
                    409,
                    &json!({"error": {"message": reason}}),
                    &headers,
                );
                return Err(reason.clone());
            }
        }
    }

    // The lease spans the whole upstream exchange and drops when this frame
    // ends: concurrency and RPM are enforced against the OMLX server, while
    // a slow client reading its own body stays free. It is acquired after
    // the request body is read and before the upstream connection opens.
    // Blocking here is the point: a full proxy applies backpressure instead
    // of shedding load. The in-flight counter feeds the /stats limiter
    // snapshot; the adapter itself exposes no occupancy read.
    let t_start = Instant::now();
    stats.in_use.fetch_add(1, Ordering::Relaxed);
    let _in_use = InUseGuard(&stats.in_use);
    // The model pool carries its own live in-flight counter (S4): the
    // /stats `models` section reports it beside the default pool's, and
    // the admin responses read it for the affected pool.
    let _pool_in_use = model_pool.map(|pool| {
        pool.in_use.fetch_add(1, Ordering::Relaxed);
        InUseGuard(&pool.in_use)
    });
    // Token-aware admission first, then the concurrency lease: the token
    // budget is the scarce resource for agent turns that vary by three
    // orders of magnitude, and reserving before the lease keeps a heavy
    // context turn from holding a slot while it waits for budget. Both
    // waits are backpressure (blocking, never a rejection), and the
    // queue-wait header reports their sum.
    let admission_start = Instant::now();
    let mut admission = TokenAdmission::new(
        token_budget,
        body.as_ref()
            .map(|body| heuristic_tokens(body.len() as u64))
            .unwrap_or(0),
        reservation_estimate,
    );
    // The bounded retry policy (S3, ODD omlx-retry-backoff): one retry
    // budget per client request — `max_retries` additional attempts after
    // the first; `enabled: false` or `max_retries: 0` keeps the historical
    // single-attempt behaviour byte-identically. A retry fires only BEFORE
    // the first upstream byte is forwarded (S4): the decision is made on
    // the response head, and a stream already started is never un-sent.
    // The admission lease is released during the backoff wait and
    // re-acquired under the gates before the next attempt (nan's slot
    // handling); a client disconnect during the wait aborts the retry.
    //
    // The idempotency gate (ODD jai-inference-audit-2026-12-20 S3): the
    // retry path opens only for a request that carries a syntactically
    // valid Idempotency-Key header — present, non-empty, at most 255
    // bytes, every byte visible ASCII (0x21..=0x7E). The header itself
    // travels upstream unchanged with every attempt; the proxy verifies
    // presence and format, never the upstream's idempotency semantics —
    // the caller supplies that guarantee. A missing or invalid key means
    // a single attempt even on a normally retryable failure; `serve.retry`
    // still bounds every retry the gate opens.
    let retry = &config.serve.retry;
    let idempotency_key = head.header("idempotency-key");
    let retries_gated = idempotency_key.map(valid_idempotency_key).unwrap_or(false);
    let max_attempts = if retry.enabled && retries_gated {
        1 + retry.max_retries
    } else {
        1
    };
    // The inbound Idempotency-Key travels upstream unchanged — never
    // consumed, renamed or rewritten (ADR 0003: caller parameters are
    // preserved). The gate above reads it; the wire keeps it, on every
    // attempt, valid or not.
    let caller_headers: Vec<(&str, &str)> = match idempotency_key {
        Some(key) => vec![("Idempotency-Key", key)],
        None => Vec::new(),
    };
    let mut attempt: u64 = 0;
    let mut wait_time_ms = 0u64;
    // The lease of the attempt in flight: acquired (or re-acquired) at the
    // top of every iteration, released (`take`) before a backoff wait.
    let mut lease: Option<jai_inference_rate_limiter_adapter::Slot>;
    let mut upstream = loop {
        attempt += 1;
        // The lease spans the whole upstream exchange and drops when this
        // frame ends: concurrency and RPM are enforced against the OMLX
        // server, while a slow client reading its own body stays free. It
        // is acquired after the request body is read and before the
        // upstream connection opens. Blocking here is the point: a full
        // proxy applies backpressure instead of shedding load. The in-flight
        // counter feeds the /stats limiter snapshot; the adapter itself
        // exposes no occupancy read.
        let acquire_start = Instant::now();
        let acquired = match acquire_lease(limiter) {
            Ok(lease) => lease,
            Err(refusal) => {
                if attempt > 1 {
                    // The re-acquire failed under the gates (S4): the retry
                    // does not sneak past the gate — the request is answered
                    // with the classified upstream-failure error, and the
                    // counter records the exhaustion.
                    stats.retry_exhausted.fetch_add(1, Ordering::Relaxed);
                    stats.error();
                    // The proxy-answered 502 reaches the usage/v1 log like its
                    // siblings (one row per proxy-answered request): the retry
                    // could not be re-acquired under the gates, no upstream
                    // attempt followed — usage_seen false, the model the
                    // pre-loop parse named when it named one, the token keys
                    // absent.
                    if let Some(log) = request_log {
                        log.record(&request_log_row(model.as_deref(), 502, wait_time_ms, None));
                    }
                    let mut headers =
                        backpressure_headers(wait_time_ms, stats, limiter, model_pool);
                    headers.extend(rate_limit_headers(limiter));
                    let message = "the retry could not be re-acquired under the gates".to_string();
                    let _ = write_json_headers(
                        client,
                        502,
                        &json!({"error": {"message": message}}),
                        &headers,
                    );
                    return Err(message);
                }
                let wait_time_ms = admission_start.elapsed().as_millis() as u64;
                stats.error();
                // The refusal reaches the usage/v1 log too (nan's
                // recordRefusal: "a refusal is a failure with no tokens"): the
                // proxy answered the refusal status, the upstream was never
                // touched — usage_seen false, the model the admission path
                // read from the body when it named one, the token keys absent.
                if let Some(log) = request_log {
                    log.record(&request_log_row(model.as_deref(), 503, wait_time_ms, None));
                }
                let mut headers = backpressure_headers(wait_time_ms, stats, limiter, model_pool);
                // A shed (Overloaded) carries the Retry-After hint so the
                // client backs off instead of hammering a full queue (S9).
                if let Some(secs) = refusal.retry_after {
                    headers.push(("Retry-After", secs.to_string()));
                }
                // The draft-12 rate-limit report rides the refusal too (S8).
                headers.extend(rate_limit_headers(limiter));
                let _ = write_json_headers(
                    client,
                    503,
                    &json!({"error": {"message": refusal.message}}),
                    &headers,
                );
                return Err(refusal.message);
            }
        };
        if attempt == 1 {
            wait_time_ms = admission_start.elapsed().as_millis() as u64;
        } else {
            // The re-acquire's wait rides the queue-wait header too: the
            // request blocked in admission across every attempt.
            wait_time_ms += acquire_start.elapsed().as_millis() as u64;
        }
        lease = Some(acquired);

        let request = Request {
            method: &head.method,
            path: &head.path,
            api_key: config.api_key.as_deref(),
            body: body.as_deref(),
            content_type: head.header("content-type"),
        };

        match http::open_watched(
            &config.endpoint,
            &request,
            &caller_headers,
            &mut disconnected,
            UPSTREAM_POLL_INTERVAL,
            config::READ_TIMEOUT,
        ) {
            Ok(connection) => {
                // A retryable 5XX before the first upstream byte (S3/S4):
                // release the lease, wait the backoff — the upstream's
                // `Retry-After` honoured and capped when it states one —
                // and re-acquire under the gates for the next attempt.
                if attempt < max_attempts && retryable_upstream_status(connection.head.status) {
                    let wait = retry_after_wait(&connection.head, retry.retry_after_cap)
                        .unwrap_or_else(|| {
                            backoff_delay(attempt, retry.backoff_base, retry.backoff_max)
                        });
                    // The attempt's connection is dropped unread: the proxy
                    // opens a fresh connection per request (no pool to
                    // return to), so nan's bounded drain has nothing to
                    // reclaim here — and a drain on a stalled body could
                    // hold the retry for the whole read budget.
                    drop(connection);
                    // Release the lease before the wait: the retry must not
                    // hold concurrency capacity while it waits (nan's slot
                    // handling). `take` drops the Slot — the release.
                    lease.take();
                    stats.upstream_retries.fetch_add(1, Ordering::Relaxed);
                    if !wait_for_retry(wait, &mut disconnected) {
                        // The client left during the wait (S4): the retry
                        // is aborted — never a second upstream attempt for
                        // a client that is gone.
                        stats.error();
                        return Err(http::CLIENT_DISCONNECTED.to_string());
                    }
                    continue;
                }
                break connection;
            }
            Err(err) => {
                // A transport failure is retried exactly like a retryable
                // status (S3) — but never the proxy's own deadlines and
                // never a client departure: [`retry_transport_failure`]
                // carries the closed set. A dead upstream stated no
                // Retry-After, so the wait is the capped backoff.
                if attempt < max_attempts && retry_transport_failure(&err) {
                    // Release the lease before the wait, exactly like the
                    // status path: the retry must not hold concurrency
                    // capacity while it waits.
                    lease.take();
                    stats.upstream_retries.fetch_add(1, Ordering::Relaxed);
                    if !wait_for_retry(
                        backoff_delay(attempt, retry.backoff_base, retry.backoff_max),
                        &mut disconnected,
                    ) {
                        stats.error();
                        return Err(http::CLIENT_DISCONNECTED.to_string());
                    }
                    continue;
                }
                // The retry budget is spent on a transport failure (S4):
                // the counter records the exhaustion before the classified
                // 502. Reaching here with a retryable transport failure
                // means the budget is spent — the attempts below the bound
                // already continued.
                if retry.enabled && retry.max_retries > 0 && retry_transport_failure(&err) {
                    stats.retry_exhausted.fetch_add(1, Ordering::Relaxed);
                }
                stats.error();
                // The dead-upstream attempt reaches the usage/v1 log too (nan
                // logs dead-upstream attempts the same way): the proxy answered
                // its own 502, the upstream never answered — usage_seen false,
                // the model the body named when it named one, the token keys
                // absent. The failure cause stays out of the row: omlx's row
                // vocabulary carries none, and the shared schema reserves
                // `upstream_failure` for nan.
                if let Some(log) = request_log {
                    log.record(&request_log_row(model.as_deref(), 502, wait_time_ms, None));
                }
                let mut extra = backpressure_headers(wait_time_ms, stats, limiter, model_pool);
                extra.extend(rate_limit_headers(limiter));
                let _ =
                    write_json_headers(client, 502, &json!({"error": {"message": err}}), &extra);
                return Err(format!("upstream request failed: {err}"));
            }
        }
    };
    // The retry budget is spent on a retryable status (S4): the last
    // attempt still answered a retryable 5XX — the client gets the last
    // upstream response, unchanged (the retry is additive: with the budget
    // spent the answer is exactly what a single-attempt proxy would have
    // delivered), and the counter records the exhaustion. Reaching the
    // break with a retryable status means the budget is spent: the attempts
    // below the bound already continued.
    if retry.enabled && retry.max_retries > 0 && retryable_upstream_status(upstream.head.status) {
        stats.retry_exhausted.fetch_add(1, Ordering::Relaxed);
        // The idempotency gate (ODD jai-inference-audit-2026-12-20 S3):
        // the retry path never opened for this request — it carries no
        // valid Idempotency-Key — so the single attempt's retryable answer
        // is replaced with the proxy's own classified error, never the raw
        // upstream body. With a valid key the spent budget answers the
        // last upstream response, unchanged.
        if !retries_gated {
            stats.error();
            let message = format!(
                "the upstream answered {} and the request carries no valid Idempotency-Key, so the retry path does not open",
                upstream.head.status
            );
            let mut extra = backpressure_headers(wait_time_ms, stats, limiter, model_pool);
            extra.extend(rate_limit_headers(limiter));
            let _ =
                write_json_headers(client, 502, &json!({"error": {"message": message}}), &extra);
            return Err(message);
        }
    }
    let _lease = lease;

    let content_type = upstream
        .head
        .header("content-type")
        .unwrap_or("application/json")
        .to_string();
    let mut extra = backpressure_headers(wait_time_ms, stats, limiter, model_pool);
    extra.extend(passthrough_headers(&upstream.head));
    // The draft-12 rate-limit report rides the proxied response too (S8): the
    // snapshot is taken here, after the grant this very request made.
    extra.extend(rate_limit_headers(limiter));
    // The loop-guard inject action rides the proxied answer as an additive
    // header (T2, S3): the body is never rewritten — the client adapter
    // reads the marker and decides how to deliver the break prompt (the
    // prompt text itself lives in the proxy's `loop_guard` config).
    if loop_guard_inject {
        extra.push(("X-Omlx-Loop-Guard", "inject".to_string()));
    }
    http::write_response_head(client, upstream.head.status, &content_type, &extra)
        .map_err(|err| format!("writing the response head: {err}"))?;

    // Forward body bytes as they arrive and flush each chunk, so a streamed
    // answer reaches the client at the upstream's cadence, not ours. The
    // bounded tail is a ring buffer (S3): the per-chunk cost is O(chunk),
    // never an O(capacity) memmove; it feeds both the request-log usage
    // extraction and the tok/s estimate, and the stream itself is never
    // buffered. The first and last body chunks give TTFT and the generation
    // wall time.
    let mut writer = FlushWriter { stream: client };
    let mut tail = TailRing::new(config.serve.log_tail_bytes);
    let mut first_chunk: Option<Instant> = None;
    let mut last_chunk: Option<Instant> = None;
    let mut body_bytes: u64 = 0;
    let mut ttft_ms: Option<u64> = None;
    let forward_result = upstream.read_body_watch(
        &mut |chunk| {
            let now = Instant::now();
            if first_chunk.is_none() {
                first_chunk = Some(now);
                ttft_ms = Some(t_start.elapsed().as_millis() as u64);
            }
            last_chunk = Some(now);
            body_bytes += chunk.len() as u64;
            writer.write_all(chunk)?;
            writer.flush()?;
            tail.push(chunk);
            Ok(())
        },
        &mut disconnected,
        UPSTREAM_POLL_INTERVAL,
        config::READ_TIMEOUT,
    );
    if let Err(err) = forward_result {
        stats.error();
        // Client disconnect or mid-stream failure: settle with the heuristic
        // over the bytes actually received — the completion reserve is
        // refunded minus that estimate (documented choice: a partial stream
        // charges what was delivered, never the whole reserve).
        admission.settle(heuristic_tokens(body_bytes));
        // S11 (F8): the interrupted request still reaches the usage/v1 log —
        // one row with the status it actually ended with (the head the wire
        // already carries) and an honest `usage_seen`: the partial tail's
        // usage block when it arrived and parsed before the failure, absent
        // (never zero-invented) when it did not.
        if let Some(log) = request_log {
            let (tail_first, tail_second) = tail.segments();
            let usage = usage_from_segments(tail_first, tail_second);
            log.record(&request_log_row(
                model.as_deref(),
                upstream.head.status,
                wait_time_ms,
                usage,
            ));
        }
        return Err(format!("forwarding the response body: {err}"));
    }
    let (tail_first, tail_second) = tail.segments();
    let usage = usage_from_segments(tail_first, tail_second);
    // Settle the token reservation with the real charge: the upstream usage
    // block when parseable from the bounded tail, else the ~4-bytes-per-token
    // heuristic over the response body (documented approximation).
    admission.settle(match usage {
        Some(usage) => usage.completion_tokens,
        None => heuristic_tokens(body_bytes),
    });
    // Cumulative token accounting (S3): the settled usage — the same block
    // the request log row records — accumulates into the /stats counters at
    // the exact point the reservation settles.
    stats.record_usage(usage);
    stats.served();
    if let Some(ttft) = ttft_ms {
        stats.record(RequestSample {
            ttft_ms: ttft,
            tok_s: tok_s_of(usage, body_bytes, first_chunk, last_chunk),
        });
    }
    if let Some(log) = request_log {
        log.record(&request_log_row(
            model.as_deref(),
            upstream.head.status,
            wait_time_ms,
            usage,
        ));
    }
    Ok(())
}

/// The adapter config the proxy builds at startup (S9/F3): the configured
/// limits, plus the finite waiter bound the config layer deliberately
/// leaves unset. `limits.max_waiters` `None` means "unconfigured" — the
/// proxy applies [`config::DEFAULT_MAX_WAITERS`] so a flood or a disconnect
/// can never park unbounded threads — while a configured bound passes
/// through untouched, including the deliberate `Some(0)` ("never park").
pub(super) fn effective_adapter_config(
    config: &Config,
) -> Result<jai_inference_rate_limiter_adapter::Config, String> {
    let mut built = config.limits.try_adapter_config()?;
    if built.max_waiters.is_none() {
        built.max_waiters = Some(config::DEFAULT_MAX_WAITERS);
    }
    Ok(built)
}

/// One configured model's admission pool (ODD omlx-per-model-limits T2):
/// its own [`RateLimiter`] built from the model's effective limits (the
/// config-declared per-model overrides over the top-level limits), its own
/// token budget when the model's block names `max_tokens_per_minute` (a
/// block without one keeps the default budget — S3), and the pool's live
/// in-flight counter (the same `in_use` contract the default pool's /stats
/// section carries).
pub(super) struct ModelPool {
    pub limiter: Arc<RateLimiter>,
    pub budget: Option<Arc<TokenBudget>>,
    pub in_use: AtomicUsize,
}

/// The config-declared per-model pools (L2 design decision): one pool per
/// configured model id, built at startup from `limits.models`. The set is
/// finite — a request can never mint a pool, because the map comes from the
/// config, not from the request's client-chosen `model` field. A model id
/// absent from the map (or an absent model id) resolves to the default
/// pool and budget (S3); with no `models` map the proxy is byte-identical
/// to a build without the key.
#[derive(Default)]
pub(super) struct ModelPools {
    pools: BTreeMap<String, ModelPool>,
}

impl ModelPools {
    /// Build one pool per configured model id. Every pool validates like
    /// the default pool's: a degenerate per-model limit is a startup
    /// failure naming the model and the key, never a pool that admits
    /// nothing forever. The waiter bound is applied exactly like the
    /// default pool's ([`effective_adapter_config`]): the config layer's
    /// `None` is the "unconfigured" marker.
    pub(super) fn build(config: &Config) -> Result<Self, String> {
        let mut pools = BTreeMap::new();
        for model in config.limits.model_ids() {
            let mut built = config
                .limits
                .try_adapter_config_for_model(&model)
                .map_err(|err| format!("per-model limits for {model:?}: {err}"))?;
            if built.max_waiters.is_none() {
                built.max_waiters = Some(config::DEFAULT_MAX_WAITERS);
            }
            // A model budget exists only when the model's own block names
            // `max_tokens_per_minute`; a block without one is served by
            // the default budget (S3, L2).
            let budget = config
                .limits
                .models
                .get(&model)
                .and_then(|limits| limits.max_tokens_per_minute)
                .map(|max| {
                    Arc::new(
                        TokenBudget::new(max)
                            .with_timings(config.serve.token_window, config.serve.token_poll)
                            .with_wait_deadline(config.serve.token_wait),
                    )
                });
            pools.insert(
                model,
                ModelPool {
                    limiter: Arc::new(RateLimiter::new(built)),
                    budget,
                    in_use: AtomicUsize::new(0),
                },
            );
        }
        Ok(Self { pools })
    }

    /// The pool of a configured model id, or `None` for an id absent from
    /// the map (the request then keeps the default pool — S3).
    pub(super) fn pool_for(&self, model: &str) -> Option<&ModelPool> {
        self.pools.get(model)
    }

    /// The configured pools, in stable sorted order (the /stats section).
    pub(super) fn pools(&self) -> &BTreeMap<String, ModelPool> {
        &self.pools
    }

    /// Whether no model is configured (byte-identical /stats).
    pub(super) fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }

    /// The number of configured pools; the tests read it.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.pools.len()
    }
}

/// Bounds the live connections the proxy serves at once. The bound is
/// finite by default (S1, ODD audit-consolidation-4 T1, 256): a connection
/// beyond the limit is answered 503 in the overload shape instead of
/// spawning another thread. Only the explicit `0` opt-out (`None`) keeps
/// the historical unbounded one-thread-per-connection behaviour. Lock-free:
/// a slot is taken with one atomic fetch against the limit and released
/// when the handler frame ends.
pub(super) struct ConnGate {
    live: AtomicUsize,
    max: usize,
}

impl ConnGate {
    pub(super) fn new(max: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            max,
        }
    }

    /// Take a slot, or `None` when the limit is already reached: the
    /// connection is refused, never queued. The guard carries its own
    /// reference, so it can move into the connection's thread.
    pub(super) fn try_enter(self: &Arc<Self>) -> Option<ConnGuard> {
        if self.live.fetch_add(1, Ordering::Relaxed) < self.max {
            Some(ConnGuard(Arc::clone(self)))
        } else {
            // Give the slot back: the refusal is not a live connection.
            self.live.fetch_sub(1, Ordering::Relaxed);
            None
        }
    }

    /// Live connections right now; the tests read it.
    #[cfg(test)]
    pub(super) fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

/// Releases one connection slot when the handler frame ends, on every path.
pub(super) struct ConnGuard(Arc<ConnGate>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Write a JSON body with the proxy's own framing: close-delimited.
pub(super) fn write_json(
    client: &mut TcpStream,
    status: u16,
    value: &serde_json::Value,
) -> Result<(), String> {
    write_json_headers(client, status, value, &[])
}

/// Like `write_json`, with extra response headers (the backpressure hints).
pub(super) fn write_json_headers(
    client: &mut TcpStream,
    status: u16,
    value: &serde_json::Value,
    extra_headers: &[(&str, String)],
) -> Result<(), String> {
    http::write_response_head(client, status, "application/json", extra_headers)
        .map_err(|err| format!("writing the response head: {err}"))?;
    let body = format!("{}\n", value);
    client
        .write_all(body.as_bytes())
        .and_then(|_| client.flush())
        .map_err(|err| format!("writing the response body: {err}"))
}
