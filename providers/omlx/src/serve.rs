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
//! appends one metadata-only JSON line per forwarded request — interrupted
//! streams included (never bodies, headers or credentials); without the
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

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::config::{self, AdaptiveConfig, Config};
use crate::http::{self, Request};
use jai_inference_rate_limiter_adapter::RateLimiter;
use loop_guard::{LoopAction, LoopPolicy, LoopVerdict, Signal};

/// The finite client-write bound (S11/F8, ODD resilience-efficiency-2 T8):
/// how long one forwarded chunk may take to write to a serving client before
/// the request is interrupted. Per chunk write, never per stream: a
/// legitimately slow answer whose chunks each write promptly is unaffected;
/// a client that stopped reading holds the thread, the lease and the
/// reservation for at most this long, then the request is interrupted and its
/// usage/v1 row lands. S11 names no configurability for this bound (unlike
/// S9/S10), so it is a documented constant, not a config key. The forwarding
/// writer enforces it tightly per chunk — see [`FlushWriter`].
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// The idle-watch poll interval (ODD omlx-cancellation T1, S4/S5): how
/// often the upstream read retries while the upstream is idle, and how
/// often the client-disconnect probe is polled. A client disconnect (FIN or
/// RST) is noticed within one interval — bounded latency well below
/// `config::READ_TIMEOUT` — without a second thread, without a dependency
/// and without depending on the upstream producing another byte.
const UPSTREAM_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The client-socket probe's read timeout: the probe's `peek` must return
/// promptly when the client is alive and idle, so it never blocks the
/// forwarding thread. One millisecond — the probe rides the same poll
/// interval's slack.
const CLIENT_PROBE_TIMEOUT: Duration = Duration::from_millis(1);

const USAGE: &str = "\
usage: omlx-client serve [--port N] [--request-log PATH]

    --port <N>           port to listen on (default: 8082, config serve.port);
                         1-65535, not 0
    --request-log <PATH> append one JSON line per forwarded request,
                         interrupted streams included (a usage/v1 record):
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
failing. An opt-in `adaptive` block in the same limits object turns on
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
/admin/limits sets max_concurrent and/or max_requests_per_minute;
/admin/limits/reset restores the configured defaults and clears any
adaptive override; /admin/admission/unblock raises the effective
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
        Some(Arc::new(LoopGuardState::new(policy)))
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
            ))),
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
                    let mut headers = backpressure_headers(0, &stats);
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

fn handle(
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

fn route(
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
                    let mut headers = backpressure_headers(wait_time_ms, stats);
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
                let mut headers = backpressure_headers(wait_time_ms, stats);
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
                let mut extra = backpressure_headers(wait_time_ms, stats);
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
            let mut extra = backpressure_headers(wait_time_ms, stats);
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
    let mut extra = backpressure_headers(wait_time_ms, stats);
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

/// One forwarded request's observability sample: TTFT in milliseconds (from
/// the request fully read to the first upstream response body byte) and an
/// optional tok/s (None when the generation wall time is not measurable).
#[derive(Clone, Copy)]
struct RequestSample {
    ttft_ms: u64,
    tok_s: Option<f64>,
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

/// Dispatch one `/admin` request: guard the peer and the method, read the
/// body, run the operation, and answer with the effective state (200) or
/// the proxy's error shape (4xx). Local only: no lease, no upstream, no
/// serving-surface counter.
fn handle_admin(
    client: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    head: &http::RequestHead,
    config: &Config,
    limiter: &RateLimiter,
    stats: &ProxyStats,
    adaptive: Option<&AdaptiveController>,
) -> Result<(), String> {
    // S10: loopback-only. The listener binds 127.0.0.1 today; the guard is
    // explicit so a future non-loopback bind never exposes the surface.
    if !client
        .peer_addr()
        .map(|addr| peer_is_loopback(&addr))
        .unwrap_or(false)
    {
        let message = "admin endpoints are loopback-only".to_string();
        let _ = write_json(client, 403, &json!({"error": {"message": message}}));
        return Err(message);
    }
    // The surface is POST-only: a GET on an admin path is a mistake, never
    // a read endpoint (the read surface stays /healthz and /stats).
    if head.method != "POST" {
        let message = format!("admin endpoints accept POST only (got {})", head.method);
        let _ = write_json(client, 405, &json!({"error": {"message": message}}));
        return Err(message);
    }
    // The admin body is exempt from the in-flight budget (S10/F10): these
    // are local control operations — an operator tuning limits during an
    // overload must never be refused because client bodies hold the budget.
    let body = match read_request_body(
        reader,
        head,
        config.serve.max_body_bytes,
        config.serve.read_timeout,
        None,
    ) {
        Ok(read) => read.map(|(bytes, _guard)| bytes),
        Err(failure) => {
            // S5: drain the announced body before the refusal closes, so the
            // close is a clean FIN and the client receives the well-formed
            // refusal instead of an RST-truncated empty one.
            drain_announced_body(reader, head);
            let _ = write_json(client, failure.0, &json!({"error": {"message": failure.1}}));
            return Err(failure.1);
        }
    };
    let value = match parse_admin_body(body.as_deref()) {
        Ok(value) => value,
        Err((status, message)) => {
            let _ = write_json(client, status, &json!({"error": {"message": message}}));
            return Err(message);
        }
    };
    let path = head.path.split('?').next().unwrap_or("");
    let result = match path {
        "/admin/limits" => admin_set_limits(limiter, &value),
        "/admin/limits/reset" => admin_reset_limits(config, limiter, adaptive),
        "/admin/admission/unblock" => admin_unblock(config, limiter, adaptive, &value),
        "/admin/adaptive/pause" => admin_adaptive(adaptive, true),
        "/admin/adaptive/resume" => admin_adaptive(adaptive, false),
        _ => {
            let message = format!("unknown admin endpoint {path}");
            let _ = write_json(client, 404, &json!({"error": {"message": message}}));
            return Err(message);
        }
    };
    match result {
        Ok(()) => write_json(client, 200, &stats.admin_effective_state()),
        Err((status, message)) => {
            let _ = write_json(client, status, &json!({"error": {"message": message}}));
            Err(message)
        }
    }
}

/// True for the loopback peers the admin surface serves: 127.0.0.0/8 and
/// ::1. The listener binds 127.0.0.1 today; this guard is the explicit
/// S10 backstop.
fn peer_is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Parse an admin request body: absent or whitespace-only is an empty
/// object; anything else must be a JSON object.
fn parse_admin_body(body: Option<&[u8]>) -> Result<serde_json::Value, (u16, String)> {
    let Some(body) = body else {
        return Ok(json!({}));
    };
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|err| (400u16, format!("invalid JSON body: {err}")))?;
    if !value.is_object() {
        return Err((400, "the admin body must be a JSON object".to_string()));
    }
    Ok(value)
}

/// Read one optional non-negative integer member of an admin body.
fn admin_u64_member(
    value: &serde_json::Value,
    key: &str,
    what: &str,
) -> Result<Option<usize>, (u16, String)> {
    match value.get(key) {
        None => Ok(None),
        Some(serde_json::Value::Null) => Err((
            400,
            format!("{key} must be a positive integer (null is not accepted)"),
        )),
        Some(number) => {
            let raw = number.as_u64().ok_or((
                400u16,
                format!("{key} must be a non-negative integer or null ({what})"),
            ))?;
            Ok(Some(
                usize::try_from(raw).map_err(|_| (400u16, format!("{key} is too large")))?,
            ))
        }
    }
}

/// `POST /admin/limits` — set max_concurrent and/or
/// max_requests_per_minute. The adapter's own validation is the gate
/// (zero concurrency and `Some(0)` RPM are refused, nothing changes); a
/// rejected call rolls the whole thing back, so a partial pair never
/// lands. An explicit `null` RPM disables rate limiting (the adapter's
/// documented `None` semantics).
fn admin_set_limits(limiter: &RateLimiter, value: &serde_json::Value) -> Result<(), (u16, String)> {
    let concurrency = admin_u64_member(value, "max_concurrent", "concurrency")?;
    let rpm = match value.get("max_requests_per_minute") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(number) => Some(Some(
            number
                .as_u64()
                .ok_or((
                    400u16,
                    "max_requests_per_minute must be a non-negative integer or null".to_string(),
                ))?
                .try_into()
                .map_err(|_| (400u16, "max_requests_per_minute is too large".to_string()))?,
        )),
    };
    if concurrency.is_none() && rpm.is_none() {
        return Err((
            400,
            "provide max_concurrent and/or max_requests_per_minute".to_string(),
        ));
    }
    // The adapter validates (zero is refused, nothing changes); a rejected
    // second setter rolls the first back, so the call is all-or-nothing.
    let previous = limiter.stats().max_concurrent;
    if let Some(value) = concurrency {
        limiter
            .set_max_concurrent(value)
            .map_err(|err| (400u16, err.to_string()))?;
    }
    if let Some(value) = rpm {
        if let Err(err) = limiter.set_max_requests_per_minute(value) {
            let _ = limiter.set_max_concurrent(previous);
            return Err((400u16, err.to_string()));
        }
    }
    Ok(())
}

/// `POST /admin/limits/reset` — restore the startup defaults from
/// `config.limits` (the values the limiter was built from) and clear any
/// adaptive override: the controller's pause flags reset, and its next
/// tick adapts from the restored limits (the limiter is the source of
/// truth, so the restored values are never overwritten by a stale one).
fn admin_reset_limits(
    config: &Config,
    limiter: &RateLimiter,
    adaptive: Option<&AdaptiveController>,
) -> Result<(), (u16, String)> {
    // The configured limits passed startup validation, so the setters
    // cannot refuse them; the 500 is a defensive backstop, never a path.
    limiter
        .set_max_concurrent(config.limits.max_concurrent)
        .map_err(|err| (500u16, err.to_string()))?;
    limiter
        .set_max_requests_per_minute(config.limits.max_requests_per_minute)
        .map_err(|err| (500u16, err.to_string()))?;
    if let Some(controller) = adaptive {
        controller.manual_resume();
    }
    Ok(())
}

/// `POST /admin/admission/unblock` — "desatascar la cola": raise the
/// effective concurrency through `set_max_concurrent`, which signals the
/// parked waiters the new capacity admits. There is no queue to flush:
/// backpressure is blocking admission, and raising the limit is what
/// releases it. With no caller-supplied value the target is the configured
/// ceiling — the adaptive band ceiling when the controller is enabled, the
/// configured `max_concurrent` otherwise.
fn admin_unblock(
    config: &Config,
    limiter: &RateLimiter,
    adaptive: Option<&AdaptiveController>,
    value: &serde_json::Value,
) -> Result<(), (u16, String)> {
    let ceiling = adaptive
        .map(|controller| controller.concurrency_ceiling())
        .unwrap_or(config.limits.max_concurrent);
    let target = match value.get("max_concurrent") {
        None | Some(serde_json::Value::Null) => ceiling,
        Some(number) => {
            let raw = number.as_u64().ok_or((
                400u16,
                "max_concurrent must be a positive integer".to_string(),
            ))?;
            let target = usize::try_from(raw)
                .map_err(|_| (400u16, "max_concurrent is too large".to_string()))?;
            if target == 0 {
                return Err((400, "max_concurrent must be at least 1".to_string()));
            }
            target
        }
    };
    limiter
        .set_max_concurrent(target)
        .map_err(|err| (400u16, err.to_string()))?;
    Ok(())
}

/// `POST /admin/adaptive/pause` and `/admin/adaptive/resume` — the
/// controller's manual pause control. Pause forces the controller's floor
/// (concurrency 1, the pause RPM) and holds it until an explicit resume:
/// it never calls `set_enforced` (the kill switch that DISABLES
/// enforcement — the opposite of pausing). Resume clears the pause so the
/// next control tick recomputes the limits from the live evidence; it does
/// not touch the limits itself. Both only mean something with the
/// controller enabled: without one they refuse with 409.
fn admin_adaptive(adaptive: Option<&AdaptiveController>, pause: bool) -> Result<(), (u16, String)> {
    let Some(controller) = adaptive else {
        return Err((
            409,
            "adaptive overload control is not enabled; there is no controller to control"
                .to_string(),
        ));
    };
    if pause {
        controller.manual_pause();
    } else {
        controller.manual_resume();
    }
    Ok(())
}

/// The live aggregates behind GET /stats: counters plus a bounded recent
/// window of samples. Everything is in-memory and metadata-only — bodies,
/// headers and credentials never enter it.
struct ProxyStats {
    requests_served: AtomicU64,
    errors: AtomicU64,
    /// Unified telemetry (ODD gateway-production-readiness T5, S7): every
    /// request that reaches the serving surface counts here, refusals
    /// included — the common `requests_total`. `/healthz` and `/stats` answer
    /// before it, the same deal the nan relay keeps for its admin endpoints.
    requests_total: AtomicU64,
    /// Requests currently holding or waiting for a lease. The adapter exposes
    /// no occupancy read, so the proxy counts its own frames.
    in_use: AtomicUsize,
    /// The limiter behind the `/stats` limiter snapshot (R7/R6 counters:
    /// admitted, shed, timed out, shadow-blocked, wait nanoseconds, head
    /// waiter age, kill-switch state). Read at snapshot time — including the
    /// LIVE effective `max_concurrent`/`rpm_limit` (S3/audit #3), the same
    /// source the admin responses use, so a runtime setter (`/admin/limits`,
    /// adaptive adaptation) is reflected immediately.
    limiter: Arc<RateLimiter>,
    /// The token budget behind /stats' `tokens` section, when enabled.
    token_budget: Option<Arc<TokenBudget>>,
    /// Cumulative token totals (S3): what was actually served and settled,
    /// accumulated from the per-request usage block the proxy parses for the
    /// request log. They only move when the upstream usage block was
    /// parseable — the heuristic fallback has no usage to count.
    cumulative_prompt_tokens: AtomicU64,
    cumulative_completion_tokens: AtomicU64,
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
    loop_guard: Option<Arc<LoopGuardState>>,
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
    upstream_retries: AtomicU64,
    /// Requests answered with the proxy's own classified upstream-failure
    /// error because the retry budget was spent, or because the retry could
    /// not be re-acquired under the gates (S4 — nan's `RetryExhausted`). A
    /// spent budget on a retryable status answers the last upstream
    /// response instead; the counter records the exhaustion either way.
    retry_exhausted: AtomicU64,
}

impl ProxyStats {
    fn new(token_budget: Option<Arc<TokenBudget>>, limiter: Arc<RateLimiter>) -> Self {
        Self {
            requests_served: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            requests_total: AtomicU64::new(0),
            in_use: AtomicUsize::new(0),
            limiter,
            token_budget,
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
    fn with_adaptive(mut self, adaptive: Option<Arc<AdaptiveController>>) -> Self {
        self.adaptive = adaptive;
        self
    }

    /// Attach the loop guard (T2, S3/S4/S6). Additive: the snapshot gains a
    /// `loop_guard` section only when a guard is attached; every
    /// pre-existing field keeps its own value.
    fn with_loop_guard(mut self, loop_guard: Option<Arc<LoopGuardState>>) -> Self {
        self.loop_guard = loop_guard;
        self
    }

    /// Attach the request log (S2). Additive: the snapshot gains a
    /// `request_log` section only when a log is attached; every
    /// pre-existing field keeps its own value.
    fn with_request_log(mut self, request_log: Option<Arc<RequestLog>>) -> Self {
        self.request_log = request_log;
        self
    }

    /// Attach the aggregate in-flight body budget (S10/F10). Additive: the
    /// serving surface enforces it only when attached.
    fn with_body_budget(mut self, body_budget: Arc<BodyBudget>) -> Self {
        self.body_budget = Some(body_budget);
        self
    }

    /// The attached body budget (S10/F10), read per request frame.
    fn body_budget(&self) -> Option<&BodyBudget> {
        self.body_budget.as_deref()
    }

    /// Set the size of the bounded recent window (S4/T4 config drift):
    /// the default equals the historical literal, the configured value
    /// replaces it. At least 1; the layer refuses 0 before it gets here.
    fn with_stats_window(mut self, stats_window: usize) -> Self {
        self.stats_window = stats_window;
        self
    }

    fn served(&self) {
        self.requests_served.fetch_add(1, Ordering::Relaxed);
    }

    fn error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Accumulate one settled request's usage into the cumulative token
    /// counters (S3): the same usage the request log row records, settled at
    /// the same point. A request without a parseable usage block counts
    /// nothing — the heuristic fallback has no usage to count.
    fn record_usage(&self, usage: Option<Usage>) {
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

    fn record(&self, sample: RequestSample) {
        if let Ok(mut window) = self.window.lock() {
            if window.len() == self.stats_window {
                window.pop_front();
            }
            window.push_back(sample);
        }
    }

    fn snapshot(&self) -> serde_json::Value {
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
    fn admin_effective_state(&self) -> serde_json::Value {
        let limiter_stats = self.limiter.stats();
        let mut value = json!({
            "ok": true,
            "limiter": {
                "in_use": self.in_use.load(Ordering::Relaxed),
                "max_concurrent": limiter_stats.max_concurrent,
                "admitted_total": limiter_stats.admitted_total,
                "shed_total": limiter_stats.shed_total,
                "timed_out_total": limiter_stats.timed_out_total,
                "shadow_blocked_total": limiter_stats.shadow_blocked_total,
                "wait_nanos_total": limiter_stats.wait_nanos_total,
                "oldest_wait_ms": limiter_stats.oldest_wait.map(|wait| wait.as_millis() as u64),
                "enforced": self.limiter.is_enforced(),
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

/// The bounded signal history the loop guard evaluates against: the most
/// recent signals, oldest first. The repeat-signature and burn-rate
/// detectors only look back a few entries; the bound keeps the memory flat
/// regardless of how long the proxy runs.
const LOOP_GUARD_HISTORY: usize = 64;

/// The loop-guard runtime state: the configured policy, the bounded signal
/// history, and the /stats observability counters. Opt-in — `ProxyStats`
/// holds `None` (the default) and the proxy behaves byte-identically to a
/// build without it.
struct LoopGuardState {
    /// The composed policy evaluated on every serving request.
    policy: LoopPolicy,
    /// The provider key the policy belongs to (the /stats report).
    provider: String,
    /// Monotonic origin for the caller-injected signal timestamps: the
    /// detectors compare timestamps relatively and never read a clock.
    start: Instant,
    /// The bounded chronological history of recent signals (the current one
    /// is excluded at evaluation time).
    history: Mutex<VecDeque<Signal>>,
    /// Proxy-observed turn counter: every evaluated request, starting at 1.
    turns: AtomicU64,
    /// Proxy-observed tool counter: evaluated requests that carried an
    /// explicit tool-signature header (a declared tool call).
    tools: AtomicU64,
    /// How many requests the guard has evaluated (the /stats count).
    evaluations: AtomicU64,
    /// The last verdict's action, as the /stats `last_action` name.
    last_action: Mutex<Option<String>>,
    /// The last verdict's stop reason, as the /stats `last_reason` (`None`
    /// unless the last action was a stop).
    last_reason: Mutex<Option<String>>,
}

impl LoopGuardState {
    fn new(policy: LoopPolicy) -> Self {
        let provider = policy.provider().to_string();
        Self {
            policy,
            provider,
            start: Instant::now(),
            history: Mutex::new(VecDeque::with_capacity(LOOP_GUARD_HISTORY)),
            turns: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            evaluations: AtomicU64::new(0),
            last_action: Mutex::new(None),
            last_reason: Mutex::new(None),
        }
    }

    /// The chronological history of recent signals (excluding the current
    /// one), for the policy evaluation.
    fn history_snapshot(&self) -> Vec<Signal> {
        self.history
            .lock()
            .map(|history| history.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Record one evaluated request: the signal joins the bounded history,
    /// the evaluation count advances, and the verdict's action becomes the
    /// /stats `last_action` (a stop's reason the `last_reason`).
    fn record(&self, signal: Signal, verdict: &LoopVerdict) {
        if let Ok(mut history) = self.history.lock() {
            if history.len() == LOOP_GUARD_HISTORY {
                history.pop_front();
            }
            history.push_back(signal);
        }
        self.evaluations.fetch_add(1, Ordering::Relaxed);
        let action = match &verdict.action {
            LoopAction::Observe => "observe",
            LoopAction::Inject { .. } => "inject",
            LoopAction::Stop { .. } => "stop",
        };
        if let Ok(mut last) = self.last_action.lock() {
            *last = Some(action.to_string());
        }
        let reason = match &verdict.action {
            LoopAction::Stop { reason } => Some(reason.clone()),
            _ => None,
        };
        if let Ok(mut last) = self.last_reason.lock() {
            *last = reason;
        }
    }

    /// The /stats `loop_guard` section (additive): the guard's state.
    fn snapshot_section(&self) -> serde_json::Value {
        json!({
            "enabled": true,
            "provider": self.provider,
            "last_action": self
                .last_action
                .lock()
                .ok()
                .and_then(|action| action.clone())
                .unwrap_or_else(|| "observe".to_string()),
            "last_reason": self.last_reason.lock().ok().and_then(|reason| reason.clone()),
            "evaluations": self.evaluations.load(Ordering::Relaxed),
        })
    }
}

/// Hash one tool-call signature string into the `u64` the detectors compare.
/// Deterministic within a process (the std hasher with fixed keys): the same
/// signature always hashes the same, so the repeat detector sees a run.
fn hash_tool_signature(text: &str) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::hash::DefaultHasher::new();
    hasher.write(text.as_bytes());
    hasher.finish()
}

/// Build the signal for one serving request from data the proxy already has
/// (S5): the tool-signature hash — the client-declared `X-Omlx-Tool-Signature`
/// header when present, else the request line (`METHOD path`); the
/// proxy-observed turn and tool counters; the documented chars/4 body
/// estimate as `tokens_in` (unknown output stays `None`); and a
/// caller-injected monotonic timestamp. Conversation contents are never
/// parsed; unknown fields stay `None`, never 0.
fn loop_guard_signal(
    state: &LoopGuardState,
    head: &http::RequestHead,
    bare_path: &str,
    body: Option<&[u8]>,
) -> Signal {
    let declared = head
        .header("x-omlx-tool-signature")
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let turn_index = state.turns.fetch_add(1, Ordering::Relaxed) + 1;
    let tool_count = if declared.is_some() {
        state.tools.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        state.tools.load(Ordering::Relaxed)
    };
    let signature = match declared {
        Some(text) => Some(hash_tool_signature(text)),
        None => {
            // No declared tool call: the request line is the only
            // non-conversation signature the proxy can see.
            Some(hash_tool_signature(&format!(
                "{} {}",
                head.method, bare_path
            )))
        }
    };
    let mut signal = Signal::new(turn_index, tool_count, state.start.elapsed());
    signal.tool_signature_hash = signature;
    signal.tokens_in = body.map(|body| heuristic_tokens(body.len() as u64));
    signal
}

// ── The adaptive overload controller (S4/T4) ─────────────────────────────
//
// A bounded, deterministic, explainable online controller living inside the
// proxy: no new service, no new binary, no new thread. It reads pressure
// signals (the host sampler, the limiter's own occupancy and queue, the
// cumulative token throughput), smooths them with an EWMA, and adapts the
// limiter's effective concurrency and RPM within configurable floor/ceiling
// bands with additive-increase/multiplicative-decrease.
//
// Under sustained extreme pressure it PAUSES admissions by flooring the
// limits (concurrency 1, RPM the small pause floor). It deliberately does
// NOT touch `RateLimiter::set_enforced`: verified semantics —
// `set_enforced(false)` is the kill switch that sends every later acquire
// down the shadow path (admitted immediately, never parked, shed or timed
// out), i.e. it DISABLES enforcement, the opposite of pausing. The pause
// model is the floor band, and the kill switch stays untouched.
//
// The control loop has no thread of its own. `ProxyStats` triggers it on
// every admission and every /stats scrape, gated by `interval_secs` and a
// non-blocking claim, so at most one sample runs at a time. The due tick
// per interval runs the sampler on the triggering thread — spawning the
// binary and polling it up to `adaptive.sampler_timeout_secs` (default 2 s)
// — so at most one
// admission or /stats scrape per interval can be delayed by up to ~2 s.
// Opt-in (default off); an unknown sampler result leaves pressure unknown
// and the controller inert. The sampler and the clock are injectable (S10):
// tests drive both deterministically and never touch live hardware.

/// One host pressure reading, in the shape the controller scores. Every
/// field is optional: `None` means unknown — never zero (the OS_monitor
/// hard rule). `stale` marks a reading served from the sampler's cache
/// after a failed call.
#[derive(Clone, Debug, Default, PartialEq)]
struct PressureSample {
    gpu_utilization_percent: Option<f64>,
    vram_used_percent: Option<f64>,
    memory_pressure_level: Option<u32>,
    memory_pressure: Option<String>,
    swap_used_percent: Option<f64>,
    stale: bool,
}

impl PressureSample {
    /// True when the reading carries no host evidence at all: every signal
    /// unknown. The controller treats it as "no evidence" — never as zero
    /// pressure, never as high pressure.
    fn is_unknown(&self) -> bool {
        self.gpu_utilization_percent.is_none()
            && self.vram_used_percent.is_none()
            && self.memory_pressure_level.is_none()
            && self.memory_pressure.is_none()
            && self.swap_used_percent.is_none()
    }
}

/// The injectable pressure sampler (S10): one host reading per call. The
/// default implementation shells out to the local OS_monitor JSON binary;
/// tests supply deterministic fakes. The Swift binary is never required at
/// build or test time.
trait PressureSampler: Send + Sync {
    fn sample(&self) -> PressureSample;

    /// The resolved binary pathname this sampler shells out to, when it
    /// has one. The /stats `adaptive` section reports it so an operator can
    /// tell "no sampler configured" from "sampler configured but failing".
    /// The default is `None` — the deterministic test fakes have no binary.
    fn bin(&self) -> Option<&str> {
        None
    }
}

/// The injectable clock (S10): the control loop's only time source, so
/// tests advance time deterministically. Milliseconds since an arbitrary
/// epoch; only differences matter.
trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// The production clock: wall milliseconds since the Unix epoch.
struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// The default sampler: shells out to the OS_monitor app
/// (`OSMonitorApp --system-stats --json`), parses the one-snapshot JSON
/// (T1 schema) and returns it. Best-effort by contract: any failure —
/// no binary configured, missing binary, non-zero exit, timeout,
/// unparseable output, foreign schema — serves the cached last good
/// reading (marked `stale`) or an all-unknown sample. Unknown is never
/// zero pressure. The bounded wait for one call is `timeout` (S4/T4:
/// `adaptive.sampler_timeout_secs`, default 2 s).
struct OSMonitorSampler {
    /// The resolved binary pathname, or `None` when neither
    /// `adaptive.sampler_bin` nor `OMLX_OS_MONITOR_BIN` names one (advisory
    /// R1-002: no machine-specific default). `None` never spawns: every
    /// sample is unknown and the controller stays inert.
    bin: Option<String>,
    /// The bounded wait for one sampler call (S4/T4 config drift).
    timeout: Duration,
    last_good: Mutex<Option<PressureSample>>,
}

impl OSMonitorSampler {
    fn new(bin: Option<String>) -> Self {
        Self {
            bin,
            timeout: config::DEFAULT_SAMPLER_TIMEOUT,
            last_good: Mutex::new(None),
        }
    }

    /// Set the bounded wait for one sampler call (S4/T4 config drift).
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// One best-effort run: spawn, bounded wait, parse. `None` on any
    /// failure — including no configured binary — the caller falls back to
    /// the cache or unknown.
    fn run(&self) -> Option<PressureSample> {
        let mut child = Command::new(self.bin.as_deref()?)
            .arg("--system-stats")
            .arg("--json")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        // Bounded wait on the calling thread: poll until the deadline, then
        // kill. No helper thread, no unbounded block.
        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait().ok()? {
                Some(status) if status.success() => break,
                Some(_) => return None,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        let mut stdout = child.stdout.take()?;
        let mut text = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut text).ok()?;
        parse_system_stats_json(&text)
    }
}

impl PressureSampler for OSMonitorSampler {
    fn bin(&self) -> Option<&str> {
        self.bin.as_deref()
    }

    fn sample(&self) -> PressureSample {
        // S12 (F12): the cache lock is never held across `run()` — a slow
        // sampler (up to `adaptive.sampler_timeout_secs`) must not block any
        // other reader of the last good reading, and its run must not extend
        // any lock hold. Snapshot the cache, run unlocked, store after.
        let cached = self
            .last_good
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match self.run() {
            Some(sample) => {
                *self.last_good.lock().unwrap_or_else(|e| e.into_inner()) = Some(sample.clone());
                sample
            }
            None => cached
                .map(|sample| PressureSample {
                    stale: true,
                    ..sample
                })
                .unwrap_or_default(),
        }
    }
}

/// Resolve the sampler binary: the configured `adaptive.sampler_bin`
/// first, else the `OMLX_OS_MONITOR_BIN` environment override. There is
/// deliberately no machine-specific default (advisory R1-002): with
/// neither set the sampler is unavailable — every sample is unknown and
/// the controller stays inert, never zero pressure and never a startup
/// error. The /stats `adaptive` section reports the resolved pathname
/// (or `null`) together with the sampler health.
fn resolve_sampler_bin(configured: Option<String>) -> Option<String> {
    configured
        .or_else(|| std::env::var("OMLX_OS_MONITOR_BIN").ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Parse one `osmonitor/system-stats` snapshot (T1 schema) into a
/// [`PressureSample`]. Keys are always present in the schema; a null (or
/// missing) key stays `None` — unknown, never 0. A foreign schema or junk
/// is not a reading.
fn parse_system_stats_json(text: &str) -> Option<PressureSample> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("schema")?.as_str()? != "osmonitor/system-stats" {
        return None;
    }
    let gpu = value.get("gpu");
    let memory = value.get("memory");
    let swap = value.get("swap");
    let number =
        |value: Option<&serde_json::Value>, key: &str| -> Option<f64> { value?.get(key)?.as_f64() };
    let swap_used = number(swap, "used_bytes");
    let swap_total = number(swap, "total_bytes");
    let swap_used_percent = match (swap_used, swap_total) {
        (Some(used), Some(total)) if total > 0.0 => Some(used / total * 100.0),
        _ => None,
    };
    Some(PressureSample {
        gpu_utilization_percent: number(gpu, "utilization_percent"),
        vram_used_percent: number(gpu, "memory_used_percent"),
        memory_pressure_level: memory
            .and_then(|memory| memory.get("pressure_level"))
            .and_then(|level| level.as_u64())
            .map(|level| level as u32),
        memory_pressure: memory
            .and_then(|memory| memory.get("pressure"))
            .and_then(|pressure| pressure.as_str())
            .map(str::to_string),
        swap_used_percent,
        stale: false,
    })
}

/// The bounded [0,1] signals the controller scores, one per input the
/// design names. `None` = unknown: the signal is excluded from the score
/// and its weight renormalizes away — unknown never becomes zero pressure.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PressureSignals {
    gpu: Option<f64>,
    vram: Option<f64>,
    memory: Option<f64>,
    occupancy: Option<f64>,
    queue: Option<f64>,
    throughput: Option<f64>,
}

/// Build the bounded signals from one host reading plus the proxy's own
/// measurements (limiter occupancy, queue depth, token throughput). The
/// queue is always measurable: an empty queue is a real 0.0, not unknown.
///
/// The references are the configured points (S4/T4) that map the raw
/// readings onto [0,1]: the oldest parked waiter at `queue_wait_ref_ms`
/// (`adaptive.queue_wait_ref_ms`, default 5 s) is full queue pressure;
/// `throughput_ref_tokens_per_s` (`adaptive.throughput_ref_tokens_per_s`,
/// default 1000) completion tokens per second is full throughput pressure.
/// The score's weights (`adaptive.signal_weights`, default
/// [0.25, 0.2, 0.2, 0.2, 0.1, 0.05] in gpu, vram, memory, occupancy, queue,
/// throughput order) live with [`pressure_score`].
fn pressure_signals(
    sample: &PressureSample,
    in_use: usize,
    max_concurrent: usize,
    oldest_wait_ms: Option<u64>,
    throughput: Option<f64>,
    queue_wait_ref_ms: f64,
    throughput_ref_tokens_per_s: f64,
) -> PressureSignals {
    let clamp01 = |value: f64| value.clamp(0.0, 1.0);
    // Memory pressure: the level (0 normal, 1 warn, 2 critical) maps onto
    // [0,1]; the word carries the signal when the level is null. A word
    // outside the known set is unknown — None, never a fabricated 0.0
    // (audit L2: unknown never zero).
    let memory = match sample.memory_pressure_level {
        Some(level) => Some(clamp01(level as f64 / 2.0)),
        None => sample
            .memory_pressure
            .as_deref()
            .and_then(|word| match word {
                "critical" => Some(1.0),
                "warn" => Some(0.5),
                _ => None,
            }),
    };
    PressureSignals {
        gpu: sample
            .gpu_utilization_percent
            .map(|percent| clamp01(percent / 100.0)),
        vram: sample
            .vram_used_percent
            .map(|percent| clamp01(percent / 100.0)),
        memory,
        occupancy: if max_concurrent == 0 {
            None
        } else {
            Some(clamp01(in_use as f64 / max_concurrent as f64))
        },
        queue: Some(clamp01(
            oldest_wait_ms.map(|ms| ms as f64).unwrap_or(0.0) / queue_wait_ref_ms,
        )),
        throughput: throughput.map(|rate| clamp01(rate / throughput_ref_tokens_per_s)),
    }
}

/// The weighted score over the signals present, or `None` when every
/// signal is unknown — never zero. The weights are the configured set
/// (S4/T4: `adaptive.signal_weights`, default [0.25, 0.2, 0.2, 0.2, 0.1,
/// 0.05] in gpu, vram, memory, occupancy, queue, throughput order); when a
/// signal is unknown its weight is redistributed over the signals present.
fn pressure_score(signals: &PressureSignals, weights: [f64; 6]) -> Option<f64> {
    let values = [
        signals.gpu,
        signals.vram,
        signals.memory,
        signals.occupancy,
        signals.queue,
        signals.throughput,
    ];
    let mut weighted = 0.0;
    let mut weight = 0.0;
    for (value, slot) in values.iter().zip(weights) {
        if let Some(value) = value {
            weighted += slot * value.clamp(0.0, 1.0);
            weight += slot;
        }
    }
    if weight == 0.0 {
        None
    } else {
        Some(weighted / weight)
    }
}

/// The mutable controller state. The effective limits are NOT stored here:
/// the limiter's `Stats` is the source of truth, so an external `set_max_*`
/// call is never overwritten by a stale controller value.
#[derive(Default)]
struct ControllerState {
    /// EWMA-smoothed pressure score; `None` until the first scored sample.
    ewma: Option<f64>,
    /// The last raw score, for the /stats section.
    last_raw_score: Option<f64>,
    /// Consecutive samples at or above the extreme threshold.
    extreme_count: u32,
    /// True while admissions are paused at the floor.
    paused: bool,
    /// True while a manual admin pause holds the floor: the control loop
    /// neither adapts nor lifts it until an explicit resume.
    manual_paused: bool,
    /// Wall ms of the last control tick (the interval gate).
    last_run_ms: Option<u64>,
    /// Control ticks executed (scored samples). An unknown sample is no
    /// evidence and does not count.
    ticks: u64,
    /// Baseline for the token-throughput delta: the cumulative completion
    /// total and the wall ms it was read at.
    last_tokens: Option<u64>,
    last_tokens_ms: Option<u64>,
    /// Fresh (non-cached) sampler readings observed so far (advisory
    /// R4-002): a reading is a fresh sample carrying at least one host
    /// signal. 0 means the sampler has never produced a usable reading —
    /// no binary configured, every call failed, or every parse all-unknown.
    /// The /stats sampler-health fields report it.
    sampler_readings: u64,
    /// True when the most recent observed sample was a cached replay — the
    /// most recent sampler call failed and the last good reading served it.
    sampler_stale: bool,
}

/// The adaptive overload controller (S4/T4). See the section comment above
/// for the design contract: EWMA-smoothed bounded signals, AIMD adaptation
/// within floor/ceiling bands, extreme-pressure pause by flooring the
/// limits (never the `set_enforced` kill switch), no thread of its own.
struct AdaptiveController {
    config: AdaptiveConfig,
    sampler: Arc<dyn PressureSampler>,
    clock: Arc<dyn Clock>,
    limiter: Arc<RateLimiter>,
    /// The configured limits the bands are built around, read once at
    /// construction (the limiter is built from the config, so at
    /// construction the effective limits ARE the configured ones).
    base_concurrent: usize,
    base_rpm: Option<usize>,
    state: Mutex<ControllerState>,
    /// Non-blocking claim: at most one sample runs at a time; a concurrent
    /// trigger skips instead of queuing.
    sampling: AtomicBool,
}

impl AdaptiveController {
    fn new(
        config: &AdaptiveConfig,
        sampler: Arc<dyn PressureSampler>,
        clock: Arc<dyn Clock>,
        limiter: Arc<RateLimiter>,
    ) -> Self {
        let stats = limiter.stats();
        Self {
            config: config.clone(),
            sampler,
            clock,
            limiter,
            base_concurrent: stats.max_concurrent,
            base_rpm: stats.rpm_limit,
            state: Mutex::new(ControllerState::default()),
            sampling: AtomicBool::new(false),
        }
    }

    /// One control-loop trigger, called on every admission and every /stats
    /// scrape. Gated by the interval and a non-blocking claim: within the
    /// interval, or while another thread is already sampling, the call
    /// returns without doing anything. The due tick per interval runs the
    /// sampler on the calling thread (up to `adaptive.sampler_timeout_secs`,
    /// default 2 s), so at
    /// most one admission or /stats scrape per interval can be delayed by
    /// up to ~2 s; opt-in, default off. A disabled controller is inert (S8).
    fn tick(&self, stats: &ProxyStats) {
        if !self.config.enabled {
            return;
        }
        let now = self.clock.now_ms();
        let interval_ms = self.config.interval_secs.saturating_mul(1000);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let due = match state.last_run_ms {
                None => true,
                Some(last) => now.saturating_sub(last) >= interval_ms,
            };
            if !due {
                return;
            }
            // Claim the interval slot before sampling: a failed or unknown
            // sample still consumes it, bounding the sampling rate.
            state.last_run_ms = Some(now);
        }
        // At most one sample at a time; a concurrent trigger skips.
        if self
            .sampling
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let sample = self.sampler.sample();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Sampler health (advisory R4-002): a reading is a fresh sample
            // carrying host evidence. A failed call with no cache (the
            // unknown default) and an all-unknown parse both count as no
            // reading — the controller experiences no evidence either way.
            state.sampler_stale = sample.stale;
            if !sample.stale && !sample.is_unknown() {
                state.sampler_readings += 1;
            }
            self.run(&mut state, &sample, stats);
        }
        self.sampling.store(false, Ordering::Release);
    }

    /// One scored control tick: signals → EWMA → adapt. An all-unknown
    /// sample is no evidence: the score stays null, the EWMA does not move,
    /// and the limits never change (S10: unknown never fabricates high or
    /// low pressure).
    fn run(&self, state: &mut ControllerState, sample: &PressureSample, stats: &ProxyStats) {
        // A manual admin pause holds the floor until an explicit resume:
        // the control loop neither adapts nor lifts it on its own.
        if state.manual_paused {
            return;
        }
        if sample.is_unknown() {
            return;
        }
        // The limiter's effective limits are the source of truth.
        let limiter_stats = self.limiter.stats();
        // Token throughput: the delta of the cumulative completion counter
        // since the previous scored tick, over the elapsed wall time.
        let now_ms = state.last_run_ms.unwrap_or(0);
        let completion = stats.cumulative_completion_tokens.load(Ordering::Relaxed);
        let throughput = match (state.last_tokens, state.last_tokens_ms) {
            (Some(last), Some(last_ms)) if now_ms > last_ms => {
                let delta = completion.saturating_sub(last);
                Some(delta as f64 / ((now_ms - last_ms) as f64 / 1000.0))
            }
            _ => None,
        };
        state.last_tokens = Some(completion);
        state.last_tokens_ms = Some(now_ms);

        let signals = pressure_signals(
            sample,
            limiter_stats.active,
            limiter_stats.max_concurrent,
            limiter_stats
                .oldest_wait
                .map(|wait| wait.as_millis() as u64),
            throughput,
            self.config.queue_wait_ref_ms,
            self.config.throughput_ref_tokens_per_s,
        );
        let Some(raw) = pressure_score(&signals, self.config.signal_weights) else {
            return; // every signal unknown: no evidence
        };
        state.last_raw_score = Some(raw);
        state.ewma = Some(match state.ewma {
            None => raw,
            Some(prev) => {
                let alpha = self.config.ewma_alpha.clamp(0.0, 1.0);
                alpha * raw + (1.0 - alpha) * prev
            }
        });
        let ewma = state.ewma.expect("just set");
        state.ticks += 1;

        // Extreme-pressure pause: N consecutive extreme samples floor the
        // limits. The pause is the floor band, NOT the kill switch.
        if ewma >= self.config.extreme_threshold {
            state.extreme_count = state.extreme_count.saturating_add(1);
            if state.extreme_count >= self.config.extreme_samples && !state.paused {
                state.paused = true;
                let rpm = self
                    .limiter
                    .stats()
                    .rpm_limit
                    .map(|_| self.config.pause_rpm.max(1));
                self.apply(1, rpm);
                return;
            }
        } else {
            state.extreme_count = 0;
        }

        if state.paused {
            // Stay paused until the pressure drops below the high
            // threshold, then resume at the floor band.
            if ewma < self.config.high_threshold {
                state.paused = false;
                state.extreme_count = 0;
                self.apply(self.concurrency_floor(), self.rpm_floor());
            }
            return;
        }

        // AIMD within the configured bands: multiplicative decrease when
        // the pressure is high, slow additive increase when it is low,
        // hold in between.
        let current = self.limiter.stats();
        let mut concurrency = current.max_concurrent;
        let mut rpm = current.rpm_limit;
        if ewma >= self.config.high_threshold {
            concurrency =
                ((concurrency as f64 * self.config.concurrency_decrease_factor) as usize).max(1);
            if let Some(current_rpm) = rpm {
                rpm = Some(
                    ((current_rpm as f64 * self.config.concurrency_decrease_factor) as usize)
                        .max(1),
                );
            }
        } else if ewma <= self.config.low_threshold {
            concurrency = concurrency.saturating_add(self.config.concurrency_step);
            if let Some(current_rpm) = rpm {
                rpm = Some(current_rpm.saturating_add(self.config.concurrency_step));
            }
        } else {
            return; // hold
        }
        concurrency = concurrency.clamp(self.concurrency_floor(), self.concurrency_ceiling());
        if let (Some(current_rpm), Some(floor), Some(ceiling)) =
            (rpm, self.rpm_floor(), self.rpm_ceiling())
        {
            rpm = Some(current_rpm.clamp(floor, ceiling));
        }
        self.apply(concurrency, rpm);
    }

    /// Push the effective limits to the limiter, only when they change. The
    /// limiter validates (zero is refused, nothing changes); a refused
    /// value is not retried — the next tick reads the limiter's truth again.
    fn apply(&self, concurrency: usize, rpm: Option<usize>) {
        if self.limiter.stats().max_concurrent != concurrency {
            let _ = self.limiter.set_max_concurrent(concurrency.max(1));
        }
        if self.limiter.stats().rpm_limit != rpm {
            let _ = self.limiter.set_max_requests_per_minute(rpm);
        }
    }

    /// The /stats `adaptive` section (additive): the controller's current
    /// state — enabled, the EWMA-smoothed score, the effective limits, the
    /// pause state, the tick count and the sampler health (advisory
    /// R4-002: whether the sampler ever produced a reading and its current
    /// state, so an inert controller is never silent).
    fn snapshot_section(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let limiter_stats = self.limiter.stats();
        let sampler_status = if state.sampler_readings == 0 {
            "unavailable"
        } else if state.sampler_stale {
            "stale"
        } else {
            "ok"
        };
        json!({
            "enabled": true,
            "pressure_score": state.ewma,
            "raw_score": state.last_raw_score,
            "effective_max_concurrent": limiter_stats.max_concurrent,
            "effective_max_requests_per_minute": limiter_stats.rpm_limit,
            "paused": state.paused,
            "consecutive_extreme": state.extreme_count,
            "ticks": state.ticks,
            // Sampler health (advisory R4-002), additive after the
            // pre-existing fields: `sampler_bin` the resolved pathname
            // (`null` when neither `adaptive.sampler_bin` nor
            // `OMLX_OS_MONITOR_BIN` names one — advisory R1-002 removed
            // the machine-specific default), `sampler_status` the
            // operator-facing summary (`unavailable` = no fresh reading
            // ever produced, `stale` = the most recent call failed and the
            // cached last good reading served, `ok` = the most recent
            // sample was fresh), `sampler_readings` the count of fresh
            // (non-cached) samples carrying host evidence observed and
            // `sampler_stale` whether the most recent sample was a cached
            // replay.
            "sampler_bin": self.sampler.bin(),
            "sampler_status": sampler_status,
            "sampler_readings": state.sampler_readings,
            "sampler_stale": state.sampler_stale,
        })
    }

    fn concurrency_floor(&self) -> usize {
        (self.base_concurrent * self.config.floor_percent / 100).max(1)
    }

    /// Manual pause (admin surface, ODD gateway-control-dashboard T2):
    /// force the controller's pause floor — concurrency 1, RPM the pause
    /// floor — and hold it until an explicit resume. Mirrors the
    /// extreme-pressure pause exactly, and deliberately never touches
    /// `set_enforced`: the kill switch DISABLES enforcement (every later
    /// acquire takes the shadow path), the opposite of pausing.
    fn manual_pause(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.paused = true;
        state.manual_paused = true;
        let rpm = self
            .limiter
            .stats()
            .rpm_limit
            .map(|_| self.config.pause_rpm.max(1));
        self.apply(1, rpm);
    }

    /// Manual resume (admin surface, ODD gateway-control-dashboard T2):
    /// clear the pause so the next control tick recomputes the limits from
    /// the live evidence. The limits are not touched here — the
    /// controller's next tick reads the limiter's effective limits (the
    /// source of truth) and adapts from there.
    fn manual_resume(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.paused = false;
        state.manual_paused = false;
        state.extreme_count = 0;
    }

    fn concurrency_ceiling(&self) -> usize {
        (self.base_concurrent * self.config.ceiling_percent / 100).max(1)
    }

    fn rpm_floor(&self) -> Option<usize> {
        self.base_rpm
            .map(|rpm| (rpm * self.config.floor_percent / 100).max(1))
    }

    fn rpm_ceiling(&self) -> Option<usize> {
        self.base_rpm
            .map(|rpm| (rpm * self.config.ceiling_percent / 100).max(1))
    }
}

/// A sliding one-minute token budget — the LiteLLM `tpm_limit` pattern:
/// reserve the estimate before the request touches the upstream, settle the
/// real charge when the exchange ends. Agent turns vary by three orders of
/// magnitude (a 30-token tool ping vs a 40K-token context turn); RPM and
/// concurrency treat them as equal, so one heavy session starves the rest.
/// The budget makes each turn pay for what it consumes.
struct TokenBudget {
    max_tokens_per_minute: usize,
    /// (id, reserved at, charged tokens) of live reservations, oldest first.
    entries: Mutex<Vec<(u64, Instant, u64)>>,
    next_id: AtomicU64,
    /// Width of the sliding budget window (S4/T4: `serve.token_window_secs`,
    /// default one minute, like RPM).
    window: Duration,
    /// How often a blocked admission re-checks the window (S4/T4:
    /// `serve.token_poll_ms`, default 25 ms).
    poll: Duration,
    /// How long a blocked admission may wait for the budget before the
    /// deadline admits it unreserved (S9/F3: `serve.token_wait_secs`,
    /// default 30 s).
    wait: Duration,
}

impl TokenBudget {
    fn new(max_tokens_per_minute: usize) -> Self {
        Self {
            max_tokens_per_minute,
            entries: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            window: config::DEFAULT_TOKEN_WINDOW,
            poll: config::DEFAULT_TOKEN_POLL,
            wait: config::DEFAULT_TOKEN_WAIT,
        }
    }

    /// Set the window and the re-check poll (S4/T4 config drift); the
    /// defaults equal the historical literals.
    fn with_timings(mut self, window: Duration, poll: Duration) -> Self {
        self.window = window;
        self.poll = poll;
        self
    }

    /// Set the wait deadline (S9/F3 config drift); the default equals the
    /// documented finite literal.
    fn with_wait_deadline(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Block until `estimate` fits the sliding one-minute window, then
    /// reserve it. `None` means no reservation was made: an estimate of
    /// zero has nothing to reserve, an estimate that could never fit the
    /// whole window is forwarded unreserved rather than blocked forever, a
    /// wait that outlives the deadline (`serve.token_wait_secs`, S9/F3) is
    /// admitted unreserved the same way — the budget fails open under
    /// sustained pressure instead of parking the thread forever — and a
    /// poisoned budget never hangs the proxy. A free slot never reaches the
    /// deadline: the first fit returns immediately.
    fn reserve(&self, estimate: u64) -> Option<Reservation<'_>> {
        if estimate == 0 || estimate as usize >= self.max_tokens_per_minute {
            return None;
        }
        let deadline = Instant::now() + self.wait;
        loop {
            let mut entries = match self.entries.lock() {
                Ok(entries) => entries,
                Err(_) => return None,
            };
            let now = Instant::now();
            entries.retain(|(_, at, _)| now.duration_since(*at) < self.window);
            let used: u64 = entries.iter().map(|(_, _, charged)| *charged).sum();
            if used + estimate <= self.max_tokens_per_minute as u64 {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                entries.push((id, now, estimate));
                return Some(Reservation {
                    budget: self,
                    id,
                    settled: Cell::new(false),
                });
            }
            drop(entries);
            if now >= deadline {
                return None;
            }
            std::thread::sleep(self.poll);
        }
    }

    /// The tokens currently reserved inside the window (the /stats read).
    fn reserved(&self) -> u64 {
        let Ok(entries) = self.entries.lock() else {
            return 0;
        };
        let now = Instant::now();
        entries
            .iter()
            .filter(|(_, at, _)| now.duration_since(*at) < self.window)
            .map(|(_, _, charged)| *charged)
            .sum()
    }
}

/// A held reservation. A settled reservation detaches: its charge stays in
/// the window until it ages out, which is what makes the budget accumulate.
/// An unsettled one is always removed on drop — a frame that ends without
/// settling (a 502 before the upstream opened, a misconfigured limiter)
/// refunds the full reserve, so a reservation can never leak.
struct Reservation<'a> {
    budget: &'a TokenBudget,
    id: u64,
    settled: Cell<bool>,
}

impl Reservation<'_> {
    /// Settle: replace the estimate with the real charge and detach the
    /// entry, so it ages out of the window one minute after the request was
    /// admitted (the sliding-window reading of the budget) instead of being
    /// refunded when the frame ends.
    fn settle(&self, actual: u64) {
        if let Ok(mut entries) = self.budget.entries.lock() {
            if let Some(entry) = entries.iter_mut().find(|(id, _, _)| *id == self.id) {
                entry.2 = actual;
            }
        }
        self.settled.set(true);
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.settled.get() {
            return;
        }
        if let Ok(mut entries) = self.budget.entries.lock() {
            entries.retain(|(id, _, _)| *id != self.id);
        }
    }
}

/// The token reservation one request frame holds, plus what it needs to
/// settle it: the prompt estimate, charged back when the real completion
/// is known.
struct TokenAdmission<'a> {
    reservation: Option<Reservation<'a>>,
    prompt_estimate: u64,
}

impl<'a> TokenAdmission<'a> {
    /// S6: the reservation estimate arrives precomputed — the request path
    /// read it from the body's one parse before any clamp rewrite consumed
    /// it — so the admission never re-reads the body. `prompt_estimate` is
    /// the chars/4 body estimate the settlement adds the completion charge
    /// to; a bodyless request carries 0.
    fn new(
        budget: Option<&'a TokenBudget>,
        prompt_estimate: u64,
        reservation_estimate: u64,
    ) -> Self {
        let reservation = budget.and_then(|budget| budget.reserve(reservation_estimate));
        Self {
            reservation,
            prompt_estimate,
        }
    }

    /// Settle with the real completion charge: the reservation becomes the
    /// prompt estimate plus the completion tokens actually charged.
    fn settle(&mut self, completion_tokens: u64) {
        if let Some(reservation) = &self.reservation {
            reservation.settle(self.prompt_estimate + completion_tokens);
        }
    }
}

/// The token estimate one forwarded request reserves: the request body at
/// ~4 bytes per token (the documented chars/4 heuristic — approximate by
/// design, like the tok/s estimate) plus the request's `max_tokens` when
/// it carries one, else `completion_reserve` (S4/T4:
/// `serve.default_completion_reserve`, default 1024). A bodyless request
/// (GET /models) carries no reservation: there is nothing to estimate.
///
/// S6: a parseable body never reaches this scan — the request path reads
/// `max_tokens` from its one parse of the body ([`parsed_estimate`]) — this
/// is the estimate for bodies without a parse (unparseable JSON), which the
/// scan answers lexically.
///
/// `max_tokens` is read by a targeted scan of the body — a body can be up to
/// the configured body cap (`serve.max_body_bytes`, default 64 MB) and a
/// full JSON parse just to read one integer is wasted work. The scan falls
/// back to the full parse only when it cannot answer (the key appears more
/// than once at the top level — the server may honour the other occurrence
/// — or a value is not a bare number); a scan that proves the key absent
/// needs no parse at all. The fallback is bounded: the body is rejected with
/// 413 above the configured cap before it ever reaches here, so the parse
/// can never exceed that cap.
fn estimate_request_tokens(body: Option<&[u8]>, completion_reserve: u64) -> u64 {
    let Some(body) = body else { return 0 };
    let completion = match scan_max_tokens(body) {
        MaxTokensScan::Found(value) => Some(value),
        MaxTokensScan::Ambiguous => full_parse_max_tokens(body),
        MaxTokensScan::Absent => None,
    }
    .unwrap_or(completion_reserve);
    heuristic_tokens(body.len() as u64) + completion
}

/// S6: the token estimate one forwarded request reserves, read from the
/// request's one parse of the body: chars/4 over the body plus the request's
/// top-level `max_tokens` when the parse carries one, else `completion_reserve`.
/// A body without a parse — unparseable JSON — falls back to the chars/4
/// scan, the estimate today's code gives it. A bodyless request (GET /models)
/// carries no reservation: there is nothing to estimate.
fn parsed_estimate(
    body: Option<&[u8]>,
    parsed: Option<&serde_json::Value>,
    completion_reserve: u64,
) -> u64 {
    let Some(body) = body else { return 0 };
    match parsed {
        Some(value) => {
            let completion = value
                .get("max_tokens")
                .and_then(|max| max.as_u64())
                .unwrap_or(completion_reserve);
            heuristic_tokens(body.len() as u64) + completion
        }
        None => estimate_request_tokens(Some(body), completion_reserve),
    }
}

/// The authoritative reader, kept for the scan's ambiguous cases.
fn full_parse_max_tokens(body: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("max_tokens").and_then(|max| max.as_u64()))
}

/// What the targeted `max_tokens` scan found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MaxTokensScan {
    /// A top-level `"max_tokens": <number>` pair.
    Found(u64),
    /// The key is there but the scan cannot answer: either a value is not a
    /// bare number, or the key appears more than once at the top level (the
    /// server may honour the other occurrence). Only the full parse can tell.
    Ambiguous,
    /// No top-level `"max_tokens"` key: the parse would find none either.
    Absent,
}

/// Read the top-level `max_tokens` with a single scan that respects strings
/// and nesting (the same discipline as `usage_after_key`): strings never
/// contain the key, nested objects never carry the top-level one. A key that
/// appears more than once at the top level makes the scan ambiguous — the
/// authoritative reader decides which occurrence wins.
fn scan_max_tokens(body: &[u8]) -> MaxTokensScan {
    const KEY: &[u8] = b"\"max_tokens\"";
    let mut index = 0usize;
    let mut depth = 0i64;
    let mut in_string = false;
    let mut escaped = false;
    let mut found: Option<u64> = None;
    while index < body.len() {
        let byte = body[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' => {
                // Top-level object members sit at depth 1.
                if depth == 1 && body[index..].starts_with(KEY) {
                    match number_after_colon(&body[index + KEY.len()..]) {
                        Some(value) => {
                            if found.replace(value).is_some() {
                                // A second top-level occurrence: the server
                                // may honour the other one, so the scan must
                                // not pick a winner — the full parse does.
                                return MaxTokensScan::Ambiguous;
                            }
                        }
                        None => return MaxTokensScan::Ambiguous,
                    }
                }
                in_string = true;
            }
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        index += 1;
    }
    match found {
        Some(value) => MaxTokensScan::Found(value),
        None => MaxTokensScan::Absent,
    }
}

/// After the key: optional whitespace, `:`, optional whitespace, then a bare
/// non-negative integer that the JSON grammar would end there. Anything else
/// is not answerable by the scan.
fn number_after_colon(rest: &[u8]) -> Option<u64> {
    let mut index = 0;
    while index < rest.len() && rest[index].is_ascii_whitespace() {
        index += 1;
    }
    if rest.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while index < rest.len() && rest[index].is_ascii_whitespace() {
        index += 1;
    }
    let start = index;
    while index < rest.len() && rest[index].is_ascii_digit() {
        index += 1;
    }
    if index == start {
        return None;
    }
    // A number ends at a JSON delimiter or whitespace; anything glued to it
    // (`64x`, `64.5`) is not a bare integer.
    if let Some(&next) = rest.get(index) {
        if !next.is_ascii_whitespace() && !matches!(next, b',' | b'}' | b']') {
            return None;
        }
    }
    std::str::from_utf8(&rest[start..index]).ok()?.parse().ok()
}

/// Characters a request target may carry. A control byte, a space or any
/// other byte outside this set could terminate the request line and inject a
/// header into the upstream request.
fn is_safe_target_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'/' | b'_'
                | b'-'
                | b'.'
                | b'?'
                | b'='
                | b'&'
                | b'%'
                | b':'
                | b'@'
                | b'+'
                | b','
                | b'~'
        )
}

/// Validate the inbound request line before it reaches the upstream request
/// line: the method is an uppercase ASCII token (1-16 bytes), the target
/// starts with `/` and carries only safe characters. A violation is a 400 in
/// the proxy's error shape, answered before the body, the lease and the
/// upstream are involved.
fn validate_request_line(method: &str, path: &str) -> Result<(), String> {
    if method.is_empty()
        || method.len() > 16
        || !method.bytes().all(|byte| byte.is_ascii_uppercase())
    {
        return Err(format!("invalid request method: {method:?}"));
    }
    if !path.starts_with('/') {
        return Err("invalid request target: must start with '/'".to_string());
    }
    if !path.bytes().all(is_safe_target_byte) {
        return Err(
            "invalid request target: only letters, digits and / _ - . ? = & % : @ + , ~ are allowed"
                .to_string(),
        );
    }
    Ok(())
}

/// Upstream response headers the proxy passes through instead of flattening.
/// Today: `Retry-After` on a 429, so a rate-limited client can honour the
/// upstream's own backoff instead of guessing.
fn passthrough_headers(head: &http::ResponseHead) -> Vec<(&'static str, String)> {
    if head.status == 429 {
        if let Some(retry_after) = head.header("retry-after") {
            return vec![("Retry-After", retry_after.to_string())];
        }
    }
    Vec::new()
}

/// Decrements the in-flight counter when the request frame ends, on every
/// path (success, 502, mid-stream failure).
struct InUseGuard<'a>(&'a AtomicUsize);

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
fn tok_s_of(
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
fn heuristic_tokens(body_bytes: u64) -> u64 {
    body_bytes / 4
}

/// The durable default request-log file name (S2b): the usage/v1 source
/// exists at `~/.omlx/omlx-requests.jsonl` without configuration.
const DEFAULT_REQUEST_LOG_FILE: &str = "omlx-requests.jsonl";

/// The default request-log ceiling (S2): the same cap nan's usage log keeps
/// (`DefaultMaxBytes` in `providers/nan/internal/telemetry`), so both
/// durable logs rotate under one discipline.
const DEFAULT_REQUEST_LOG_MAX_BYTES: u64 = 64 << 20; // 64 MiB

/// The request-log path in effect: the explicit `--request-log` value wins
/// (S4: the flag keeps working unchanged); otherwise the durable default
/// under `~/.omlx` (S2b). `None` when neither is available — no flag and no
/// `HOME` — so the log stays opt-in and no path is ever fabricated.
fn resolve_request_log_path(explicit: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    explicit
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".omlx").join(DEFAULT_REQUEST_LOG_FILE)))
}

/// The append-only JSONL request log: one line per forwarded request,
/// bounded by rotation (S2, nan's usage-log discipline): when the next line
/// would pass the cap, the file moves aside to `<path>.1` (replacing any
/// previous rotated file) and a fresh one opens. A rotation that cannot
/// complete keeps the log writable through the existing file — the line
/// still lands, the failure is counted (`rotation_failures`) and the next
/// write retries, so the rotation completes once the condition clears.
/// While rotation keeps failing, though, the log must not grow past the cap
/// without bound (R1-001): every failed rotation after the first sheds its
/// line instead of appending it — counted in `rotation_failures` and
/// `write_failures` — so the file stays bounded, and every write still
/// retries, so logging resumes once the condition clears. A rotation that
/// completed is never counted as a failure, even when the retired file's
/// close fails — that is not a failed rotation (S13b). An append that fails
/// loses its line: it is counted (`write_failures`, visible on `/stats`) and
/// warned once per failure episode — never silent, never a per-line spam.
/// Bodies, headers and credentials never enter it.
struct RequestLog {
    path: PathBuf,
    /// The open file and its size, guarded together: the size drives the
    /// rotation decision and must never disagree with the descriptor.
    state: Mutex<RequestLogFile>,
    max_bytes: u64,
    /// One warning per failure episode (S2): set on the first failed append,
    /// cleared by the first success that follows — a flaky disk warns per
    /// episode, never per line and never once forever.
    warned: AtomicBool,
    write_failures: AtomicU64,
    rotation_failures: AtomicU64,
}

/// The request log's open state: the descriptor, the bytes written through it
/// since the last rotation, and the rotation-failure streak.
struct RequestLogFile {
    file: std::fs::File,
    size: u64,
    /// Consecutive rotation failures since the last completed rotation or
    /// open (R1-001): drives the shed decision — the first failed rotation
    /// absorbs the line (S2), while rotation keeps failing the log stops
    /// appending past the cap. Guarded by the state mutex like the rest.
    rotation_fail_streak: u64,
}

/// The outcome of one append attempt under the state lock: the line landed,
/// the line was shed to keep the log bounded while rotation keeps failing
/// (R1-001), or the append failed and the line was lost (S2).
enum AppendOutcome {
    Landed,
    Shed,
    Failed(std::io::Error),
}

impl RequestLog {
    fn open(path: &Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .map_err(|err| format!("cannot open the request log {}: {err}", path.display()))?;
        // The size starts at the existing file's length (nan's discipline): a
        // log opened fresh and one already near the cap rotate on the same
        // rule, and a reopened log never restarts the count.
        let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            state: Mutex::new(RequestLogFile {
                file,
                size,
                rotation_fail_streak: 0,
            }),
            max_bytes: DEFAULT_REQUEST_LOG_MAX_BYTES,
            warned: AtomicBool::new(false),
            write_failures: AtomicU64::new(0),
            rotation_failures: AtomicU64::new(0),
        })
    }

    /// Set the size cap (test seam): the default equals nan's usage-log cap;
    /// the tests inject a small one to exercise rotation without writing
    /// 64 MiB.
    #[cfg(test)]
    fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    fn record(&self, line: &str) {
        let outcome = match self.state.lock() {
            Ok(mut state) => self.append_locked(&mut state, line),
            Err(_) => AppendOutcome::Failed(std::io::Error::other("request log lock poisoned")),
        };
        match outcome {
            AppendOutcome::Landed => self.note_append_result(Ok(())),
            // A shed line is counted inside the append (R1-001): both
            // counters move, the line is never appended, and the
            // append-failure episode state stays untouched — a shed is not
            // an append success.
            AppendOutcome::Shed => {}
            AppendOutcome::Failed(err) => self.note_append_result(Err(err)),
        }
    }

    /// The outcome of one append attempt (S2): a failure counts and warns
    /// once per episode — the warning re-arms on the first success — and the
    /// counter is what `/stats` reports, so a loss is never silent even
    /// between warnings. A success never uncounts a failure.
    fn note_append_result(&self, result: std::io::Result<()>) {
        match result {
            Ok(()) => self.warned.store(false, Ordering::Relaxed),
            Err(err) => {
                self.write_failures.fetch_add(1, Ordering::Relaxed);
                if !self.warned.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "omlx-client: request log append failed ({err}); continuing without it"
                    );
                }
            }
        }
    }

    /// Lost lines (S2, R1-001): failed appends plus the lines shed while
    /// rotation keeps failing past the cap — the counter `/stats` reports
    /// under `request_log.write_failures`.
    fn write_failures(&self) -> u64 {
        self.write_failures.load(Ordering::Relaxed)
    }

    /// Rotations the logger could not complete (S2, nan's discipline; S13b):
    /// a rename that failed or an open that failed. The first such rotation
    /// absorbed the line — the log stayed writable through the existing
    /// file; while rotation keeps failing, further ones shed the line to keep
    /// the file bounded (counted here and in `write_failures` as the lost
    /// line). A rotation that completed is never counted, even when the
    /// retired file's close fails.
    fn rotation_failures(&self) -> u64 {
        self.rotation_failures.load(Ordering::Relaxed)
    }

    /// One append attempt under the state lock: rotate first when the line
    /// would pass the cap, then append. The `size > 0` guard is nan's: a
    /// file that opened empty grows past the cap only when the line itself
    /// is larger than the cap — a line never splits. A rotation the logger
    /// cannot complete must not silence the log (S2, nan's discipline): the
    /// existing file stays open, the line lands through it, and the failure
    /// is counted. While rotation keeps failing, though, the log must not
    /// grow past the cap without bound (R1-001): every failed rotation after
    /// the first sheds its line — counted, never appended — until a rotation
    /// completes again.
    fn append_locked(&self, state: &mut RequestLogFile, line: &str) -> AppendOutcome {
        if state.size > 0 && state.size + line.len() as u64 > self.max_bytes {
            match self.rotate_locked(state) {
                Ok(()) => state.rotation_fail_streak = 0,
                Err(_) => {
                    self.rotation_failures.fetch_add(1, Ordering::Relaxed);
                    state.rotation_fail_streak += 1;
                    if state.rotation_fail_streak > 1 {
                        // R1-001: rotation keeps failing — appending would
                        // grow the file past the cap without bound. The line
                        // is shed: the rotation failure counted above, the
                        // lost line counted here, and the next write still
                        // retries, so logging resumes once the condition
                        // clears.
                        self.write_failures.fetch_add(1, Ordering::Relaxed);
                        return AppendOutcome::Shed;
                    }
                }
            }
        }
        if let Err(err) = state.file.write_all(line.as_bytes()) {
            return AppendOutcome::Failed(err);
        }
        if let Err(err) = state.file.flush() {
            return AppendOutcome::Failed(err);
        }
        state.size += line.len() as u64;
        AppendOutcome::Landed
    }

    /// Rotate at the cap (S2, nan's discipline): move the file aside to
    /// `<path>.1` — replacing any previous rotated file — and open a fresh
    /// one. The caller holds the state lock. A rotation that cannot complete
    /// leaves the open descriptor pointing at the log's own path: when the
    /// rename fails the file is still there and the descriptor still points
    /// at it, and when the open fails after a successful rename the rotated
    /// file is moved back. The next write retries, so a later rotation
    /// completes once the condition clears. The rotation's outcome is the
    /// rename and the fresh open alone: the retired descriptor drops on its
    /// own and a close failure there is not a failed rotation (S13b).
    fn rotate_locked(&self, state: &mut RequestLogFile) -> std::io::Result<()> {
        let mut aside_name = self.path.as_os_str().to_os_string();
        aside_name.push(".1");
        let aside = PathBuf::from(aside_name);
        let mut renamed = false;
        match std::fs::rename(&self.path, &aside) {
            Ok(()) => renamed = true,
            // The log file is gone: start a fresh one, as before.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            // The file could not be moved aside: keep the open descriptor and
            // let the caller count the failure.
            Err(err) => return Err(err),
        }
        let file = match std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(err) => {
                if renamed {
                    // Put the old file back so the open descriptor keeps
                    // pointing at the log's own path (nan's discipline).
                    let _ = std::fs::rename(&aside, &self.path);
                }
                return Err(err);
            }
        };
        state.file = file;
        state.size = 0;
        Ok(())
    }
}

/// One request-log row: ts (UTC RFC3339), status, wait_time_ms always; model
/// and the usage tokens only when they could be obtained cheaply. The row is
/// a `usage/v1` record (provider-contract §5): `usage_seen` is the honesty
/// flag — false when the upstream carried no usage block, in which case the
/// token keys stay absent, never zero-invented (S3). The optional breakdowns
/// (`cached_tokens`, `reasoning_tokens`) are emitted only when the upstream
/// reported them; a 0 breakdown is indistinguishable from not reported.
fn request_log_row(
    model: Option<&str>,
    status: u16,
    wait_time_ms: u64,
    usage: Option<Usage>,
) -> String {
    let mut row = serde_json::Map::new();
    row.insert("ts".to_string(), json!(utc_rfc3339(SystemTime::now())));
    row.insert("status".to_string(), json!(status));
    row.insert("wait_time_ms".to_string(), json!(wait_time_ms));
    if let Some(model) = model {
        row.insert("model".to_string(), json!(model));
    }
    row.insert("usage_seen".to_string(), json!(usage.is_some()));
    if let Some(usage) = usage {
        row.insert("prompt_tokens".to_string(), json!(usage.prompt_tokens));
        row.insert(
            "completion_tokens".to_string(),
            json!(usage.completion_tokens),
        );
        if usage.cached_tokens > 0 {
            row.insert("cached_tokens".to_string(), json!(usage.cached_tokens));
        }
        if usage.reasoning_tokens > 0 {
            row.insert(
                "reasoning_tokens".to_string(),
                json!(usage.reasoning_tokens),
            );
        }
    }
    format!("{}\n", serde_json::Value::Object(row))
}

/// The model id of a parsed request body — a read-only peek, the body
/// itself is forwarded untouched. S6: the serve request path parses the body
/// once and reads the model from that parse. A body without a parse
/// (unparseable), a non-object root or a non-string `model`: no model.
fn model_of_value(value: Option<&serde_json::Value>) -> Option<String> {
    value?.get("model")?.as_str().map(str::to_string)
}

/// The model id of a request body, for the log only — a read-only peek, the
/// body itself is forwarded untouched. Unparseable or absent: no model key.
/// S6: the request path no longer parses here — it reads the model from its
/// one parse ([`model_of_value`]); this byte-level entry point pins the
/// detection contract for the tests.
#[cfg(test)]
fn model_of(body: Option<&[u8]>) -> Option<String> {
    model_of_value(
        body.and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
            .as_ref(),
    )
}

/// The bounded response tail (S3): keeps the last `capacity` bytes of the
/// response stream in a ring buffer. The per-chunk cost is O(chunk) — one
/// or two copies into the ring, never the O(capacity) memmove of the
/// `drain(..excess)` it replaces — and [`TailRing::segments`] hands the
/// retained bytes to the usage extractor in stream order, borrowed (zero
/// copy) when the content has not wrapped. The buffer grows on demand
/// (R2-C, S13c): it starts empty and reaches the full capacity only for
/// streams that actually fill it, growing by copies of the data it retains —
/// never zero-fill — so a short response never allocates, let alone
/// zero-fills, the whole capacity; the ring behaviour is unchanged.
struct TailRing {
    /// The configured capacity: the retained content never exceeds it.
    capacity: usize,
    /// The backing buffer: empty at construction, grown with the data it
    /// retains up to `capacity` (R2-C) — every byte in it is retained stream
    /// content, never zero-fill padding.
    buf: Vec<u8>,
    /// The write position: also the logical start of the retained content
    /// once the ring has wrapped (the oldest byte sits there).
    pos: usize,
    /// The retained bytes, at most `capacity`.
    count: usize,
}

impl TailRing {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            buf: Vec::new(),
            pos: 0,
            count: 0,
        }
    }

    /// Retain one streamed chunk: the ring keeps the last `capacity` bytes of
    /// everything pushed so far. A chunk at least as large as the capacity
    /// keeps only its own tail.
    fn push(&mut self, chunk: &[u8]) {
        let capacity = self.capacity;
        if capacity == 0 || chunk.is_empty() {
            return;
        }
        if self.buf.len() < capacity {
            // Growing phase (R2-C): every byte so far is retained and the
            // buffer grows with the stream — copies of data, never
            // zero-fill. The first chunk that crosses the capacity fills the
            // ring in one move: the retained content is the last `capacity`
            // bytes of everything pushed, laid out contiguously with the
            // oldest byte first — the same base the ring phase's "chunk at
            // least as large as the capacity" branch keeps.
            let room = capacity - self.buf.len();
            if chunk.len() <= room {
                self.buf.extend_from_slice(chunk);
            } else if chunk.len() >= capacity {
                let mut grown = Vec::with_capacity(capacity);
                grown.extend_from_slice(&chunk[chunk.len() - capacity..]);
                self.buf = grown;
            } else {
                let keep = self.buf.len() + chunk.len() - capacity;
                let mut grown = Vec::with_capacity(capacity);
                grown.extend_from_slice(&self.buf[keep..]);
                grown.extend_from_slice(chunk);
                self.buf = grown;
            }
            self.pos = self.buf.len() % capacity;
            self.count = self.buf.len();
            return;
        }
        // Ring phase: the buffer holds exactly `capacity` bytes and the ring
        // arithmetic keeps the last `capacity` of everything pushed.
        if chunk.len() >= capacity {
            // The retained content is the chunk's own tail: one contiguous
            // copy, oldest byte first, no wrap to compute.
            let start = chunk.len() - capacity;
            self.buf.copy_from_slice(&chunk[start..]);
            self.pos = 0;
            self.count = capacity;
            return;
        }
        let head = capacity - self.pos;
        let first = head.min(chunk.len());
        self.buf[self.pos..self.pos + first].copy_from_slice(&chunk[..first]);
        let rest = &chunk[first..];
        if !rest.is_empty() {
            let second = rest.len().min(capacity);
            self.buf[..second].copy_from_slice(&rest[..second]);
        }
        self.pos = (self.pos + chunk.len()) % capacity;
        self.count = (self.count + chunk.len()).min(capacity);
    }

    /// The retained bytes in stream order: `(first, second)` where `second`
    /// is empty unless the ring wrapped — a short stream borrows one
    /// contiguous slice, and a wrapped ring splits the logical view across
    /// the buffer's end.
    fn segments(&self) -> (&[u8], &[u8]) {
        if self.count < self.capacity || self.pos == 0 {
            (&self.buf[..self.count], &[])
        } else {
            (&self.buf[self.pos..], &self.buf[..self.pos])
        }
    }
}

/// The per-request usage block the proxy extracts from the response tail:
/// the two totals the request log records, plus the reasoning and cached
/// breakdowns the cumulative counters accumulate (S3). The breakdowns are
/// optional — a usage block without them counts zero there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Usage {
    prompt_tokens: u64,
    completion_tokens: u64,
    reasoning_tokens: u64,
    cached_tokens: u64,
}

/// The byte pattern the usage extractor searches for: the `"usage"` JSON key.
const USAGE_KEY: &[u8] = b"\"usage\"";

/// Best-effort usage extraction from the retained tail of a response stream
/// (S3): the linear entry the existing tests pin — extraction over one
/// contiguous tail, the shape the drain implementation kept. The production
/// path is [`usage_from_segments`], which reads the ring's logical view
/// without copying it; this stays as the differential anchor, test-only.
#[cfg(test)]
fn usage_from_tail(tail: &[u8]) -> Option<Usage> {
    usage_from_segments(tail, &[])
}

/// Best-effort usage extraction from the retained response tail: finds a
/// `"usage"` key and parses the object that follows it, over the ring's
/// logical view — one contiguous segment (the common case) or two (the ring
/// wrapped). Every scan walks the view byte by byte, so content that
/// straddles the wrap point is found exactly as it would be in a linear
/// copy, and the usage object is parsed from a borrowed slice when it sits
/// inside one segment — only a straddling object is copied, and then only
/// its own bytes, never the whole tail. The usage block rides the final
/// chunk, so a bounded tail is enough. The extraction is byte-exact: for
/// the valid-UTF-8 inputs every test names, this is the result the
/// lossy-`String` path produced; raw bytes are never replaced with
/// substitution characters.
fn usage_from_segments(first: &[u8], second: &[u8]) -> Option<Usage> {
    let mut search_from = 0;
    while let Some(key_at) = find_usage_key(first, second, search_from) {
        if let Some(usage) = usage_after_key(first, second, key_at) {
            return Some(usage);
        }
        search_from = key_at + USAGE_KEY.len();
    }
    None
}

/// Find the next `"usage"` key at or after `from`, across up to two
/// segments: the match may straddle the segment boundary.
fn find_usage_key(first: &[u8], second: &[u8], from: usize) -> Option<usize> {
    let total = first.len() + second.len();
    let mut start = from;
    while start + USAGE_KEY.len() <= total {
        if (0..USAGE_KEY.len())
            .all(|offset| segment_byte(first, second, start + offset) == Some(USAGE_KEY[offset]))
        {
            return Some(start);
        }
        start += 1;
    }
    None
}

/// One byte of the logical view at `at`: the first segment, then the second.
fn segment_byte(first: &[u8], second: &[u8], at: usize) -> Option<u8> {
    if at < first.len() {
        first.get(at).copied()
    } else {
        second.get(at.checked_sub(first.len())?).copied()
    }
}

/// Parse the JSON object that follows a `"usage"` key, scanning braces while
/// respecting strings and escapes — over the logical view, byte by byte, so
/// the wrap point is transparent.
fn usage_after_key(first: &[u8], second: &[u8], from: usize) -> Option<Usage> {
    let total = first.len() + second.len();
    let open = (from..total).find(|at| segment_byte(first, second, *at) == Some(b'{'))?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut end = None;
    for offset in open..total {
        let byte = segment_byte(first, second, offset)?;
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(offset + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    let value: serde_json::Value =
        serde_json::from_slice(&object_bytes(first, second, open, end)).ok()?;
    let prompt = value.get("prompt_tokens")?.as_u64()?;
    let completion = value.get("completion_tokens")?.as_u64()?;
    // The breakdowns are optional: a usage block without them counts zero
    // there, never null — the counters are plain integers.
    let cached = value
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(|count| count.as_u64())
        .unwrap_or(0);
    let reasoning = value
        .get("completion_tokens_details")
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(|count| count.as_u64())
        .unwrap_or(0);
    Some(Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        reasoning_tokens: reasoning,
        cached_tokens: cached,
    })
}

/// The bytes of one logical range `[from, to)`: borrowed when the range sits
/// inside a single segment (the common case), copied — the range's own bytes,
/// never the whole tail — when it straddles the wrap point.
fn object_bytes<'a>(first: &'a [u8], second: &'a [u8], from: usize, to: usize) -> Cow<'a, [u8]> {
    if to <= first.len() {
        Cow::Borrowed(&first[from..to])
    } else if from >= first.len() {
        Cow::Borrowed(&second[from - first.len()..to - first.len()])
    } else {
        let mut bytes = Vec::with_capacity(to - from);
        for at in from..to {
            bytes.push(
                segment_byte(first, second, at).expect("the range is inside the logical view"),
            );
        }
        Cow::Owned(bytes)
    }
}

/// Current time as UTC RFC3339 with microsecond precision
/// (`2026-02-10T12:34:56.123456Z`), computed from the epoch without spawning
/// `date`. The fraction is fixed-width (6 digits, always present): two
/// identical requests in the same second emit different log bytes, so a
/// consumer that dedupes by line hash (`omlx-proxy:<FNV-1a64(line)>`) never
/// drops a row (audit #2).
fn utc_rfc3339(now: SystemTime) -> String {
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
fn civil_from_days(days: i64) -> (i64, u32, u32) {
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

/// The adapter config the proxy builds at startup (S9/F3): the configured
/// limits, plus the finite waiter bound the config layer deliberately
/// leaves unset. `limits.max_waiters` `None` means "unconfigured" — the
/// proxy applies [`config::DEFAULT_MAX_WAITERS`] so a flood or a disconnect
/// can never park unbounded threads — while a configured bound passes
/// through untouched, including the deliberate `Some(0)` ("never park").
fn effective_adapter_config(
    config: &Config,
) -> Result<jai_inference_rate_limiter_adapter::Config, String> {
    let mut built = config.limits.try_adapter_config()?;
    if built.max_waiters.is_none() {
        built.max_waiters = Some(config::DEFAULT_MAX_WAITERS);
    }
    Ok(built)
}

/// Acquire a rate-limit lease for forwarding one request. Blocks while the
/// limiter is at capacity (backpressure). `Err` carries a [`LeaseRefusal`]:
/// the limiter's `AcquireError` rendered to text, answered with 503 in the
/// proxy's overload shape instead of hanging.
fn acquire_lease(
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
struct LeaseRefusal {
    message: String,
    retry_after: Option<u64>,
}

/// Map the limiter's error contract (S4) to the client-facing refusal:
/// every variant keeps the existing 503 overload shape (the message); only
/// `Overloaded` adds `Retry-After: 1` (S9). `CostTooLarge` (R2) is
/// unreachable here: the proxy acquires with cost 1 against a validated
/// non-zero limit, so a cost can never exceed it.
fn lease_refusal(err: jai_inference_rate_limiter_adapter::AcquireError) -> LeaseRefusal {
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
fn retryable_upstream_status(status: u16) -> bool {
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
fn valid_idempotency_key(value: &str) -> bool {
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
fn retry_transport_failure(err: &str) -> bool {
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
fn backoff_delay(attempt: u64, base: Duration, max: Duration) -> Duration {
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
fn retry_after_wait(head: &http::ResponseHead, cap: Duration) -> Option<Duration> {
    let raw = head.header("retry-after")?.trim();
    let seconds: i64 = raw.parse().ok()?;
    Some(Duration::from_secs(seconds.max(0) as u64).min(cap))
}

/// Wait `wait` before the next attempt, aborting at once when the client
/// leaves (S4): the wait is sliced by the eager-disconnect poll, so a
/// client that departs during the backoff ends the request — never a second
/// upstream attempt for a client that is gone. Returns `false` when the
/// client left.
fn wait_for_retry(wait: Duration, disconnected: &mut dyn FnMut() -> bool) -> bool {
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

/// Bounds the live connections the proxy serves at once. The bound is
/// finite by default (S1, ODD audit-consolidation-4 T1, 256): a connection
/// beyond the limit is answered 503 in the overload shape instead of
/// spawning another thread. Only the explicit `0` opt-out (`None`) keeps
/// the historical unbounded one-thread-per-connection behaviour. Lock-free:
/// a slot is taken with one atomic fetch against the limit and released
/// when the handler frame ends.
struct ConnGate {
    live: AtomicUsize,
    max: usize,
}

impl ConnGate {
    fn new(max: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            max,
        }
    }

    /// Take a slot, or `None` when the limit is already reached: the
    /// connection is refused, never queued. The guard carries its own
    /// reference, so it can move into the connection's thread.
    fn try_enter(self: &Arc<Self>) -> Option<ConnGuard> {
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
    fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

/// Releases one connection slot when the handler frame ends, on every path.
struct ConnGuard(Arc<ConnGate>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::Relaxed);
    }
}

/// S10 (F10): the aggregate in-flight request-body budget. Every request
/// body the proxy buffers takes its bytes from this shared bound, so N
/// concurrent bodies cost at most `max` bytes resident instead of N × the
/// per-request cap. Lock-free, like the connection gate: a take is one
/// atomic fetch against the bound, and the guard releases the bytes when
/// the request frame ends, on every path. A take the remaining budget
/// cannot cover is refused — the request is answered 503, never queued — so
/// a flood of large bodies cannot exhaust memory.
struct BodyBudget {
    live: AtomicUsize,
    max: usize,
}

impl BodyBudget {
    fn new(max: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            max,
        }
    }

    /// Take `bytes` worth of budget, or `None` when the aggregate would
    /// exceed the bound. The guard carries its own borrow, so it can live
    /// in the request frame.
    fn try_take(&self, bytes: usize) -> Option<BodyGuard<'_>> {
        let before = self.live.fetch_add(bytes, Ordering::Relaxed);
        if before + bytes <= self.max {
            Some(BodyGuard {
                budget: self,
                bytes,
            })
        } else {
            // Give the bytes back: a refused take holds nothing.
            self.live.fetch_sub(bytes, Ordering::Relaxed);
            None
        }
    }

    /// Bytes held right now; the tests read it.
    #[cfg(test)]
    fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

/// Releases one request's body bytes when the frame ends, on every path.
struct BodyGuard<'a> {
    budget: &'a BodyBudget,
    bytes: usize,
}

impl Drop for BodyGuard<'_> {
    fn drop(&mut self) {
        self.budget.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// A client-side failure the proxy can still answer with a status code.
type ClientError = (u16, String);

/// The result of one inbound body read: the bytes plus the budget guard
/// holding them until the request frame ends, or `None` when the request
/// carries no body (the admin surface, and the unit-test default) reads
/// unbounded.
type BodyRead<'a> = Result<Option<(Vec<u8>, Option<BodyGuard<'a>>)>, ClientError>;

/// Read an inbound request body by `Content-Length`. Loopback clients (curl,
/// SDKs) always send one; chunked uploads are refused rather than misparsed.
/// `max_body` is the configured cap (S4/T4: `serve.max_body_bytes`); a body
/// beyond it is refused with 413. `body_timeout` is the per-read body-read
/// deadline (S7, ODD jai-inference-audit-2026-12-20 T6): a read that blocks
/// past it sheds the stalled client with the proxy's own classified 408
/// naming the bound, never a raw read error. `budget` is the aggregate
/// in-flight body budget (S10/F10: `serve.max_inflight_body_bytes`): the
/// announced bytes are taken from it before the buffer is allocated, and a
/// take the budget cannot cover is refused with 503 — a body is never read
/// past the aggregate bound. The returned guard holds the bytes until the
/// request frame ends; `None` (the admin surface, and the unit-test default)
/// reads unbounded.
fn read_request_body<'a, R: BufRead>(
    reader: &mut R,
    head: &http::RequestHead,
    max_body: usize,
    body_timeout: Option<Duration>,
    budget: Option<&'a BodyBudget>,
) -> BodyRead<'a> {
    if let Some(encoding) = head.header("transfer-encoding") {
        if encoding.to_ascii_lowercase().contains("chunked") {
            let message = "chunked request bodies are not supported".to_string();
            return Err((501, message));
        }
    }
    let Some(raw) = head.header("content-length") else {
        return Ok(None);
    };
    let length: usize = raw
        .trim()
        .parse()
        .map_err(|_| (400u16, format!("invalid Content-Length {raw:?}")))?;
    if length == 0 {
        return Ok(Some((Vec::new(), None)));
    }
    if length > max_body {
        return Err((
            413,
            format!("request body of {length} bytes exceeds the {max_body}-byte limit"),
        ));
    }
    // S10 (F10): the aggregate budget is taken before the allocation — a
    // body the bound cannot cover is refused, never buffered.
    let guard = match budget {
        Some(budget) => match budget.try_take(length) {
            Some(guard) => Some(guard),
            None => {
                return Err((
                    503,
                    format!(
                        "request body of {length} bytes exceeds the in-flight body budget \
                         ({} bytes in aggregate); retry shortly",
                        budget.max
                    ),
                ));
            }
        },
        None => None,
    };
    let mut buffer = vec![0u8; length];
    // S7 (ODD jai-inference-audit-2026-12-20 T6): the socket read timeout
    // fires as `TimedOut` or — on macOS and Linux, where `SO_RCVTIMEO`
    // expiry arrives as EAGAIN — as `WouldBlock`; both are the body-read
    // deadline firing. The stalled client is shed with the proxy's own
    // classified 408 naming the bound, never a raw read error. The bound is
    // per read, never per body: a client whose chunks each arrive promptly
    // is unaffected no matter how long the whole body takes.
    reader
        .read_exact(&mut buffer)
        .map_err(|err| match body_timeout {
            Some(timeout)
                if err.kind() == std::io::ErrorKind::TimedOut
                    || err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                (
                    408u16,
                    format!(
                        "client did not finish sending its request body within {} seconds",
                        timeout.as_secs()
                    ),
                )
            }
            _ => (400u16, format!("reading the request body: {err}")),
        })?;
    Ok(Some((buffer, guard)))
}

/// S5 (inflight-budget drain fix): how much of an announced request body a
/// refusal drains before it closes. A refusal that closes with the announced
/// body still unread leaves those bytes in the kernel receive buffer, and the
/// close turns into an RST that can truncate the refusal response the client
/// has not read yet — the client sees an empty 503/413 instead of the
/// well-formed one. Draining the announced body first makes the close a clean
/// FIN. The cap keeps a refusal from becoming a read bomb: a huge announced
/// body is not consumed in full, and beyond the cap the close stays as it was
/// (the RST risk is accepted for bodies this large).
const DRAIN_CAP: usize = 1024 * 1024;

/// S5: the most time a refusal waits for the announced body. A client that
/// trickles the body or never sends it must not hold the serving thread (and
/// the refusal answer) indefinitely; past the deadline the drain stops and the
/// close follows.
const DRAIN_DEADLINE: Duration = Duration::from_millis(100);

/// S5: the socket read slice of the drain — short enough that the deadline is
/// honored for a client that never sends the announced body, long enough that
/// a body already in flight is consumed without per-byte polling.
const DRAIN_POLL: Duration = Duration::from_millis(25);

/// Drain the announced request body before a refusal closes the connection
/// (S5): read and discard up to `min(announced, DRAIN_CAP)` bytes, bounded by
/// `DRAIN_DEADLINE`, so the close is a clean FIN and the client receives the
/// well-formed refusal body (503/413) instead of an RST-truncated empty one.
/// Beyond the cap or the deadline the close stays as it was. Best effort: a
/// read error or an EOF ends the drain and the close follows regardless.
fn drain_announced_body(reader: &mut BufReader<TcpStream>, head: &http::RequestHead) {
    let Some(raw) = head.header("content-length") else {
        return;
    };
    let Ok(announced) = raw.trim().parse::<usize>() else {
        return;
    };
    if announced == 0 {
        return;
    }
    // Short read slices so the deadline is honored even when the client never
    // sends the announced body; the slice never exceeds what is left to drain.
    reader.get_mut().set_read_timeout(Some(DRAIN_POLL)).ok();
    let mut remaining = announced.min(DRAIN_CAP);
    let deadline = Instant::now() + DRAIN_DEADLINE;
    let mut sink = [0u8; 8192];
    while remaining > 0 {
        if Instant::now() >= deadline {
            break;
        }
        let take = remaining.min(sink.len());
        match reader.read(&mut sink[..take]) {
            Ok(0) => break,          // EOF: the client closed; nothing left to drain.
            Ok(n) => remaining -= n, // n <= take <= remaining: no underflow.
            // The poll slice expired with no data: re-check the deadline.
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut => {}
            // A real error ends the drain; the close follows regardless.
            Err(_) => break,
        }
    }
}

/// Backpressure hints carried on every response that reached the limiter:
/// how long the request blocked in admission — the token budget, then the
/// lease (the same wait_time_ms the request log records; 0 when it did not
/// queue) and the limiter's occupancy. An agent reads them to tell "queued
/// behind you" from "server slow" and adapt (back off, reorder) instead of
/// timing out blindly.
fn backpressure_headers(wait_time_ms: u64, stats: &ProxyStats) -> Vec<(&'static str, String)> {
    vec![
        ("X-Omlx-Queue-Wait-Ms", wait_time_ms.to_string()),
        (
            "X-Omlx-Limiter-In-Use",
            // S3 (audit #3): the LIVE effective max from the limiter
            // snapshot — the same in_use/max pair /stats reports — not a
            // value captured at construction.
            format!(
                "{}/{}",
                stats.in_use.load(Ordering::Relaxed),
                stats.limiter.stats().max_concurrent
            ),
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
fn rate_limit_headers(limiter: &RateLimiter) -> Vec<(&'static str, String)> {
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
fn ceil_seconds(duration: Duration) -> u64 {
    let secs = duration.as_secs();
    if duration.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs
    }
}

/// Write a JSON body with the proxy's own framing: close-delimited.
fn write_json(
    client: &mut TcpStream,
    status: u16,
    value: &serde_json::Value,
) -> Result<(), String> {
    write_json_headers(client, status, value, &[])
}

/// Like `write_json`, with extra response headers (the backpressure hints).
fn write_json_headers(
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

/// Flushes after every write: `Write::flush` on a `TcpStream` is a no-op, so
/// this is what actually pushes each SSE event out immediately.
///
/// S11 (F8): `write_all` is bounded as a whole. A plain `write_all` on a
/// stalled client takes up to 2× `CLIENT_WRITE_TIMEOUT` per chunk — the
/// kernel may return partial progress at the timeout, and every retry then
/// restarts a fresh socket timeout — so the remaining budget of one per-chunk
/// deadline is written into the socket before every syscall: once the deadline
/// passes no syscall can block, partial progress still lands, and a stall
/// fails the chunk write at the bound.
struct FlushWriter<'a> {
    stream: &'a mut TcpStream,
}

impl Write for FlushWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.stream.write(bytes)
    }

    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let deadline = Instant::now() + CLIENT_WRITE_TIMEOUT;
        let mut written = 0;
        while written < bytes.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // The deadline passed: fail without a syscall. Rust refuses
                // a zero socket timeout (`set_write_timeout` errors on
                // `Duration::ZERO`), so a swallowed error there would leave
                // the previous timeout armed and the next syscall blocking a
                // full budget again — the guard lives here, not in the
                // socket option.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "client write deadline exceeded",
                ));
            }
            // The syscall may block at most what is left of this chunk's
            // budget: partial progress still lands, a stall fails at the
            // bound instead of restarting a fresh timeout per retry.
            let _ = self.stream.set_write_timeout(Some(remaining));
            match self.stream.write(&bytes[written..]) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole buffer",
                    ))
                }
                Ok(n) => written += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_COMPLETION_RESERVE;
    use jai_inference_rate_limiter_adapter as adapter;
    use std::io::Read;
    use std::time::Duration;

    /// Valid configurations only: the builder validates, so a degenerate
    /// value fails the expect here instead of silently breaking the limiter.
    fn limiter(max_concurrent: usize) -> adapter::RateLimiter {
        adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(max_concurrent)
                .slot_ttl(std::time::Duration::from_secs(600))
                .try_build()
                .expect("valid test configuration"),
        )
    }

    /// A `ProxyStats` wired to a small test limiter, for snapshot tests.
    fn proxy_stats(max_concurrent: usize, token_budget: Option<Arc<TokenBudget>>) -> ProxyStats {
        ProxyStats::new(token_budget, Arc::new(limiter(max_concurrent)))
    }

    /// A fresh scratch directory outside the worktree for one request-log
    /// test: unique per call, removed on drop so no test leaves scratch
    /// behind (test scratch never lives in the repository).
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "omlx-request-log-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("the scratch dir is creatable");
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A misconfigured (zero-capacity) limiter must surface as an error the
    /// proxy can answer with 503 — never a panic at startup and never a
    /// hang. The builder validates via `try_build`, and the proxy's own
    /// construction path (`Limits::try_adapter_config`) turns the error
    /// into a startup failure instead of panicking.
    #[test]
    fn zero_capacity_is_an_error_not_a_hang() {
        let err = adapter::Config::builder()
            .max_concurrent(0)
            .slot_ttl(Duration::from_secs(600))
            .try_build()
            .expect_err("a zero-capacity pool must be refused at construction, not built");
        // The typed refusal, plus the message naming the offending field
        // and its accepted range.
        assert_eq!(err, adapter::ConfigError::ZeroMaxConcurrent);
        let text = err.to_string();
        assert!(text.contains("max_concurrent"), "{text}");
        assert!(text.contains("at least 1"), "{text}");
        // The limits layer the proxy builds from rejects it the same way,
        // naming the key and its accepted range.
        let limits = crate::config::Limits {
            max_concurrent: 0,
            ..crate::config::Limits::default()
        };
        let err = limits
            .try_adapter_config()
            .expect_err("zero capacity must be rejected");
        assert!(err.contains("max_concurrent"), "{err}");
        assert!(err.contains("at least 1"), "{err}");
    }

    /// With capacity, the lease is granted and held RAII.
    #[test]
    fn capacity_grants_the_lease() {
        let _lease = acquire_lease(&limiter(1)).expect("capacity must admit");
    }

    /// A second lease beyond max_concurrent blocks while the first is held
    /// (backpressure), and is admitted once it drops.
    #[test]
    fn a_second_lease_blocks_until_the_first_drops() {
        let limiter = limiter(1);
        let first = acquire_lease(&limiter).expect("first lease");
        let limiter = Arc::new(limiter);
        let cloned = Arc::clone(&limiter);
        let started = std::time::Instant::now();
        let second = std::thread::spawn(move || acquire_lease(&cloned));
        // Give the second thread a moment to block, then release the slot.
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(first);
        let second = second
            .join()
            .expect("the thread must not panic")
            .expect("admitted after release");
        assert!(started.elapsed() >= std::time::Duration::from_millis(100));
        drop(second);
    }

    /// S9 mapping: every limiter refusal keeps the existing 503 overload
    /// shape (the message), and only the `Overloaded` shed carries the
    /// `Retry-After: 1` hint.
    #[test]
    fn the_lease_refusal_maps_the_error_contract() {
        let exhausted = lease_refusal(adapter::AcquireError::Exhausted(adapter::ExhaustedError));
        assert!(
            exhausted
                .message
                .contains("rate limiter rejected the request"),
            "{:?}",
            exhausted
        );
        assert_eq!(exhausted.retry_after, None, "Exhausted carries no hint");

        let overloaded = lease_refusal(adapter::AcquireError::Overloaded(
            adapter::OverloadedError::wait_queue_full(4),
        ));
        assert_eq!(
            overloaded.retry_after,
            Some(1),
            "a shed gets Retry-After: 1"
        );
        assert!(
            overloaded.message.contains("overloaded"),
            "the shed message names the full queue: {:?}",
            overloaded
        );

        // Unreachable through the unbounded `acquire()` the proxy uses, but
        // mapped defensively: a timeout carries no hint either.
        let timed_out = lease_refusal(adapter::AcquireError::TimedOut(adapter::AcquireTimeout));
        assert_eq!(timed_out.retry_after, None);
    }

    /// The blocking path sheds deterministically when a bounded queue is
    /// full: capacity 1 with `max_waiters(0)` refuses the second lease at
    /// once, with the `Retry-After` hint.
    #[test]
    fn acquire_lease_sheds_with_retry_after_when_the_bounded_queue_is_full() {
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(1)
                .slot_ttl(Duration::from_secs(600))
                .max_waiters(0)
                .try_build()
                .expect("valid test configuration"),
        );
        let _holder = acquire_lease(&limiter).expect("first lease");
        let refusal = acquire_lease(&limiter).expect_err("the second lease must be shed");
        assert_eq!(refusal.retry_after, Some(1));
        assert!(refusal
            .message
            .contains("rate limiter rejected the request"));
    }

    /// S9: the `/stats` limiter snapshot carries the R6/R7 counters next to
    /// the existing occupancy fields, and `enforced` reports the kill
    /// switch state.
    #[test]
    fn the_stats_snapshot_carries_the_limiter_counters() {
        let limiter = Arc::new(adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(1)
                .slot_ttl(Duration::from_secs(600))
                .mode(adapter::Mode::Shadow)
                .try_build()
                .expect("valid test configuration"),
        ));
        let stats = ProxyStats::new(None, Arc::clone(&limiter));
        let snap = stats.snapshot();
        let l = &snap["limiter"];
        assert_eq!(l["in_use"], 0);
        assert_eq!(l["max_concurrent"], 1);
        assert_eq!(l["admitted_total"], 0);
        assert_eq!(l["shed_total"], 0);
        assert_eq!(l["timed_out_total"], 0);
        assert_eq!(l["shadow_blocked_total"], 0);
        assert_eq!(l["wait_nanos_total"], 0);
        assert!(l["oldest_wait_ms"].is_null(), "nobody is parked");
        assert_eq!(l["enforced"], true, "the kill switch starts on");

        // Two shadow leases past capacity: one would-block, two grants.
        let _a = limiter.acquire().expect("shadow admits");
        let _b = limiter.acquire().expect("shadow admits");
        let snap = stats.snapshot();
        assert_eq!(snap["limiter"]["admitted_total"], 2);
        assert_eq!(snap["limiter"]["shadow_blocked_total"], 1);
        assert_eq!(snap["limiter"]["enforced"], true);
    }

    /// Unified telemetry (ODD gateway-production-readiness T5, S7): the
    /// `/stats` snapshot carries the common metric names in a `common`
    /// section, mapped from the same data the existing fields report.
    /// Additive: every pre-existing field keeps its own value.
    #[test]
    fn the_stats_snapshot_carries_the_common_metric_names() {
        let stats = proxy_stats(4, None);
        stats.error();
        let snap = stats.snapshot();
        let common = &snap["common"];
        assert!(
            !common.is_null(),
            "the /stats snapshot must carry the common metric section"
        );
        assert_eq!(common["requests_total"], 0);
        assert_eq!(common["requests_failed_total"], 1);
        assert_eq!(common["requests_rejected_total"], 0);
        // Additive: the existing fields still report the same data.
        assert_eq!(snap["errors"], 1);
        assert_eq!(snap["requests_served"], 0);
    }

    /// The common rejected count follows the limiter's own shed and timeout
    /// counters: a shed lease refusal is a proxy refusal, not an upstream
    /// failure.
    #[test]
    fn the_common_rejected_count_follows_the_limiter_sheds() {
        let limiter = Arc::new(adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(1)
                .slot_ttl(Duration::from_secs(600))
                .max_waiters(0)
                .try_build()
                .expect("valid test configuration"),
        ));
        let stats = ProxyStats::new(None, Arc::clone(&limiter));
        let _holder = acquire_lease(&limiter).expect("first lease");
        let _refusal = acquire_lease(&limiter).expect_err("the second lease must be shed");
        let snap = stats.snapshot();
        assert_eq!(snap["common"]["requests_rejected_total"], 1);
        assert_eq!(snap["limiter"]["shed_total"], 1);
    }

    #[test]
    fn formats_utc_rfc3339_from_the_epoch() {
        // The fraction is fixed-width microseconds (audit #2): the shape is
        // always `YYYY-MM-DDTHH:MM:SS.ffffffZ`.
        assert_eq!(utc_rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000000Z");
        let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600); // 2025-01-01T00:00:00Z
        assert_eq!(utc_rfc3339(new_year), "2025-01-01T00:00:00.000000Z");
        let leap_day = UNIX_EPOCH + Duration::from_secs(1_709_164_800); // 2024-02-29
        assert_eq!(utc_rfc3339(leap_day), "2024-02-29T00:00:00.000000Z");
    }

    #[test]
    fn the_request_log_ts_has_microseconds_and_same_second_rows_differ() {
        // Audit #2: the consumer dedupes the request log by line hash
        // (`omlx-proxy:<FNV-1a64(line)>`), so two identical requests in the
        // same second must produce different bytes — a byte-identical second
        // row is silently dropped and the usage totals undercount.
        let base = UNIX_EPOCH + Duration::from_secs(1_735_689_600); // 2025-01-01T00:00:00Z
        let early = utc_rfc3339(base + Duration::from_micros(123_456));
        let late = utc_rfc3339(base + Duration::from_micros(654_321));
        assert_ne!(early, late, "same-second timestamps must differ");
        // The ISO-8601/RFC3339 shape stays: `Z` suffix, fixed 6-digit fraction.
        assert_eq!(early, "2025-01-01T00:00:00.123456Z");
        assert_eq!(late, "2025-01-01T00:00:00.654321Z");
        // Two identical requests logged in the same second differ in bytes.
        let usage = Usage {
            prompt_tokens: 14,
            completion_tokens: 8,
            reasoning_tokens: 0,
            cached_tokens: 0,
        };
        let first = request_log_row(Some("fake-small"), 200, 12, Some(usage));
        let second = request_log_row(Some("fake-small"), 200, 12, Some(usage));
        assert_ne!(
            first, second,
            "identical same-second rows must not be byte-identical"
        );
        // Every other key keeps its name and value (S5 additive).
        let row_first: serde_json::Value =
            serde_json::from_str(&first).expect("one valid JSON line");
        let row_second: serde_json::Value =
            serde_json::from_str(&second).expect("one valid JSON line");
        for key in [
            "status",
            "model",
            "wait_time_ms",
            "usage_seen",
            "prompt_tokens",
            "completion_tokens",
        ] {
            assert_eq!(row_first[key], row_second[key], "{key} must be unchanged");
        }
        assert!(row_first["ts"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn extracts_usage_from_the_stream_tail() {
        // A streamed answer: the usage event rides the final chunk, before [DONE].
        let tail = b"data: {\"choices\": []}\n\ndata: {\"choices\": [], \"usage\": {\"prompt_tokens\": 14, \"completion_tokens\": 8, \"prompt_tokens_details\": {\"cached_tokens\": 12}}}\n\ndata: [DONE]\n\n";
        assert_eq!(
            usage_from_tail(tail),
            Some(Usage {
                prompt_tokens: 14,
                completion_tokens: 8,
                reasoning_tokens: 0,
                cached_tokens: 12,
            })
        );
        // Strings with braces and escapes must not fool the brace scanner.
        let tricky = b"{\"usage\": {\"note\": \"} { \\\"\", \"prompt_tokens\": 3, \"completion_tokens\": 4}}";
        assert_eq!(
            usage_from_tail(tricky),
            Some(Usage {
                prompt_tokens: 3,
                completion_tokens: 4,
                reasoning_tokens: 0,
                cached_tokens: 0,
            })
        );
        // No usage anywhere: nothing to report.
        assert_eq!(usage_from_tail(b"data: {\"choices\": []}\n\n"), None);
    }

    #[test]
    fn the_tail_ring_keeps_the_last_capacity_bytes() {
        // S3: the bounded response tail is a ring — the per-chunk cost is
        // O(chunk), never the O(capacity) memmove of the drain it replaces —
        // and the retained bytes are exactly the stream's last `capacity`
        // bytes in stream order, matching the linear reference below.
        let capacity = 8;
        let mut ring = TailRing::new(capacity);
        let mut reference: Vec<u8> = Vec::new(); // the drain implementation it replaces
        let chunks: [&[u8]; 6] = [b"abcd", b"efgh", b"ijklmnop", b"q", b"rstuvwxy", b"z"];
        for chunk in chunks {
            ring.push(chunk);
            reference.extend_from_slice(chunk);
            if reference.len() > capacity {
                let excess = reference.len() - capacity;
                reference.drain(..excess);
            }
        }
        let (first, second) = ring.segments();
        let mut retained = first.to_vec();
        retained.extend_from_slice(second);
        assert_eq!(retained, reference);
        // A single chunk larger than the capacity keeps only its own tail.
        let mut ring = TailRing::new(capacity);
        ring.push(b"0123456789abcdef");
        let (first, second) = ring.segments();
        let mut retained = first.to_vec();
        retained.extend_from_slice(second);
        assert_eq!(retained, b"89abcdef".to_vec());
        // An empty push changes nothing.
        let mut ring = TailRing::new(capacity);
        ring.push(b"ab");
        ring.push(b"");
        let (first, second) = ring.segments();
        let mut retained = first.to_vec();
        retained.extend_from_slice(second);
        assert_eq!(retained, b"ab".to_vec());
    }

    #[test]
    fn usage_extraction_through_the_ring_matches_the_linear_tail() {
        // S3 differential: the ring's retained bytes feed the same extraction
        // the linear tail feeds — identical usage for every input the
        // existing tests name, at every chunk size, with the wrap point
        // landing in different places. The linear reference is the drain
        // implementation over the same chunks: same retained bytes, same
        // result.
        let tails: [&[u8]; 3] = [
            b"data: {\"choices\": []}\n\ndata: {\"choices\": [], \"usage\": {\"prompt_tokens\": 14, \"completion_tokens\": 8, \"prompt_tokens_details\": {\"cached_tokens\": 12}}}\n\ndata: [DONE]\n\n",
            b"{\"usage\": {\"note\": \"} { \\\"\", \"prompt_tokens\": 3, \"completion_tokens\": 4}}",
            b"data: {\"choices\": []}\n\n",
        ];
        // Untruncated (capacity above every tail): the ring extraction is
        // identical to the linear one the existing tests pin.
        let wide = 4096;
        for tail in tails {
            let expected = usage_from_tail(tail);
            for chunk_size in [1usize, 7, 64, 1024] {
                let mut ring = TailRing::new(wide);
                for chunk in tail.chunks(chunk_size) {
                    ring.push(chunk);
                }
                let (first, second) = ring.segments();
                assert_eq!(
                    usage_from_segments(first, second),
                    expected,
                    "chunk size {chunk_size} must not change the extraction"
                );
            }
        }
        // Truncated by a small capacity: the ring keeps the last `capacity`
        // bytes exactly like the drain implementation, so the extraction over
        // the retained bytes is identical too.
        let narrow = 64;
        for tail in tails {
            for chunk_size in [1usize, 7, 16, 64, 1024] {
                let mut ring = TailRing::new(narrow);
                let mut reference: Vec<u8> = Vec::new();
                for chunk in tail.chunks(chunk_size) {
                    ring.push(chunk);
                    reference.extend_from_slice(chunk);
                    if reference.len() > narrow {
                        let excess = reference.len() - narrow;
                        reference.drain(..excess);
                    }
                }
                let (first, second) = ring.segments();
                assert_eq!(
                    usage_from_segments(first, second),
                    usage_from_tail(&reference),
                    "the ring must keep exactly what the drain kept (chunk size {chunk_size})"
                );
            }
        }
    }

    #[test]
    fn a_usage_object_straddling_the_wrap_point_is_found() {
        // S3: the retained content can wrap inside the ring, so a complete
        // usage object can straddle the physical wrap point — split across
        // the two segments. The segmented scan must find it exactly as the
        // linear tail does, borrowing the object when it sits inside one
        // segment and copying only the object when it straddles.
        let object = br#"{"usage": {"prompt_tokens": 7, "completion_tokens": 3}}"#;
        let capacity = 64;
        let mut stream: Vec<u8> = vec![b'p'; 20];
        stream.extend_from_slice(object);
        // 74 bytes over a 64-byte ring: the last 64 are retained — the whole
        // object plus the pad tail — and this push cadence lands the wrap
        // point inside the object.
        let mut ring = TailRing::new(capacity);
        for chunk in stream.chunks(13) {
            ring.push(chunk);
        }
        let (first, second) = ring.segments();
        let found = usage_from_segments(first, second);
        assert_eq!(
            found,
            Some(Usage {
                prompt_tokens: 7,
                completion_tokens: 3,
                reasoning_tokens: 0,
                cached_tokens: 0,
            }),
            "the straddling object is found through the ring"
        );
        // The linear tail over the same retained bytes agrees.
        let retained_start = stream.len().saturating_sub(capacity);
        assert_eq!(usage_from_tail(&stream[retained_start..]), found);
    }

    #[test]
    fn the_tail_ring_grows_on_demand_and_never_zero_fills_the_full_capacity() {
        // R2-C (S13c): the response tail must not zero-fill a full 32 KiB
        // buffer on every short response — the buffer starts empty and grows
        // with the data it retains, every buffer byte being retained stream
        // content, never zero-fill padding. The S3 ring behaviour is
        // unchanged: the retained bytes are the stream's last `capacity`
        // bytes in stream order, a chunk at least as large as the capacity
        // keeps only its own tail, and a short stream borrows one contiguous
        // slice.
        let capacity = 32768;
        let mut tail = TailRing::new(capacity);
        assert!(
            tail.buf.is_empty(),
            "nothing is allocated upfront — the tail starts empty"
        );
        // A short response keeps a buffer that grew with the data, not the
        // full capacity.
        let short: Vec<u8> = "payload".repeat(40).into_bytes(); // 280 bytes
        tail.push(&short);
        assert_eq!(
            &tail.buf[..],
            &short[..],
            "the buffer holds exactly the data pushed — no zero-fill padding"
        );
        assert!(
            tail.buf.len() < capacity,
            "a short response keeps a small buffer, not the full capacity"
        );
        let (first, second) = tail.segments();
        assert_eq!(first, &short[..]);
        assert!(
            second.is_empty(),
            "a short stream borrows one contiguous slice"
        );
        // Growing with the stream, still below the capacity.
        let mid: Vec<u8> = "filler".repeat(100).into_bytes(); // 600 bytes
        tail.push(&mid);
        let mut grown = short.clone();
        grown.extend_from_slice(&mid);
        assert_eq!(&tail.buf[..], &grown[..]);
        assert!(tail.buf.len() < capacity);
        // Crossing the capacity fills the ring exactly: the retained content
        // is the last `capacity` bytes of everything pushed.
        let big: Vec<u8> = vec![0x62u8; capacity + 1000];
        tail.push(&big);
        assert_eq!(tail.buf.len(), capacity);
        assert_eq!(tail.count, capacity);
        let mut stream = grown;
        stream.extend_from_slice(&big);
        let start = stream.len() - capacity;
        let (first, second) = tail.segments();
        let mut retained = first.to_vec();
        retained.extend_from_slice(second);
        assert_eq!(
            retained,
            stream[start..].to_vec(),
            "the ring keeps the stream's last capacity bytes"
        );
        // Ring behaviour continues once the ring is full: a further chunk
        // evicts the oldest bytes and the view splits across the wrap.
        tail.push(b"XYZW");
        assert_eq!(tail.count, capacity);
        let (first, second) = tail.segments();
        assert_eq!(first.len() + second.len(), capacity);
        let mut retained = first.to_vec();
        retained.extend_from_slice(second);
        let mut expected: Vec<u8> = vec![0x62u8; capacity - 4];
        expected.extend_from_slice(b"XYZW");
        assert_eq!(retained, expected);
        // A chunk at least as large as the capacity keeps only its own tail.
        let huge: Vec<u8> = vec![0x63u8; capacity + 7];
        tail.push(&huge);
        let (first, second) = tail.segments();
        let mut retained = first.to_vec();
        retained.extend_from_slice(second);
        assert_eq!(retained, vec![0x63u8; capacity]);
    }

    #[test]
    fn reads_the_model_from_the_request_body_only() {
        assert_eq!(
            model_of(Some(br#"{"model":"fake-small"}"#)).as_deref(),
            Some("fake-small")
        );
        assert_eq!(model_of(Some(b"not json")), None);
        assert_eq!(model_of(None), None);
    }

    /// S6: the serve request path reads the model from its one parse — the
    /// parsed-value entry point answers exactly what the byte entry point
    /// answers for every body shape the contract names, including the
    /// unparseable and no-model cases the request log depends on.
    #[test]
    fn the_model_is_read_from_the_one_parse() {
        // A string model: the id.
        let value: serde_json::Value =
            serde_json::from_slice(br#"{"model":"fake-small"}"#).expect("valid JSON");
        assert_eq!(model_of_value(Some(&value)).as_deref(), Some("fake-small"));
        // A non-string model: no model.
        let value: serde_json::Value =
            serde_json::from_slice(br#"{"model":42}"#).expect("valid JSON");
        assert_eq!(model_of_value(Some(&value)), None);
        // A non-object root: no model, never a panic.
        let value: serde_json::Value =
            serde_json::from_slice(br#"["fake-small"]"#).expect("valid JSON");
        assert_eq!(model_of_value(Some(&value)), None);
        // A body without a parse (unparseable): no model.
        assert_eq!(model_of_value(None), None);
        // The byte entry point (the pin the tests keep) agrees on every
        // shape — the one parse must never drift from it.
        let bodies: &[Option<&[u8]>] = &[
            Some(br#"{"model":"fake-small"}"#),
            Some(br#"{"model":42}"#),
            Some(br#"["fake-small"]"#),
            Some(br#"{"model":null}"#),
            Some(b"not json"),
            None,
        ];
        for body in bodies.iter().copied() {
            let parsed =
                body.and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok());
            assert_eq!(model_of(body), model_of_value(parsed.as_ref()));
        }
    }

    #[test]
    fn the_log_row_carries_no_body_content() {
        let line = request_log_row(
            Some("fake-small"),
            200,
            12,
            Some(Usage {
                prompt_tokens: 14,
                completion_tokens: 8,
                reasoning_tokens: 0,
                cached_tokens: 0,
            }),
        );
        let row: serde_json::Value = serde_json::from_str(&line).expect("one valid JSON line");
        assert_eq!(row["status"], 200);
        assert_eq!(row["model"], "fake-small");
        assert_eq!(row["wait_time_ms"], 12);
        assert_eq!(row["prompt_tokens"], 14);
        assert_eq!(row["completion_tokens"], 8);
        assert!(row["ts"].as_str().unwrap().ends_with('Z'));
        // Without the cheap fields, the keys are simply absent.
        let bare: serde_json::Value = serde_json::from_str(&request_log_row(None, 502, 0, None))
            .expect("one valid JSON line");
        assert!(bare.get("model").is_none() && bare.get("prompt_tokens").is_none());
    }

    #[test]
    fn the_log_row_carries_the_usage_v1_breakdowns_and_honesty_flag() {
        // usage/v1 (provider-contract §5, T2): a row whose upstream usage
        // block parsed carries all four token kinds plus usage_seen=true.
        let line = request_log_row(
            Some("fake-small"),
            200,
            12,
            Some(Usage {
                prompt_tokens: 1240,
                completion_tokens: 312,
                reasoning_tokens: 96,
                cached_tokens: 512,
            }),
        );
        let row: serde_json::Value = serde_json::from_str(&line).expect("one valid JSON line");
        // The pre-existing keys keep their names and semantics (S4).
        assert_eq!(row["status"], 200);
        assert_eq!(row["model"], "fake-small");
        assert_eq!(row["wait_time_ms"], 12);
        assert!(row["ts"].as_str().unwrap().ends_with('Z'));
        assert_eq!(row["prompt_tokens"], 1240);
        assert_eq!(row["completion_tokens"], 312);
        // The additive usage/v1 keys.
        assert_eq!(row["cached_tokens"], 512);
        assert_eq!(row["reasoning_tokens"], 96);
        assert_eq!(row["usage_seen"], true);
    }

    #[test]
    fn the_log_row_never_zero_invents_tokens_without_a_usage_block() {
        // No usage block: usage_seen=false and every token key stays absent
        // — never a fabricated 0 (S3).
        let bare: serde_json::Value = serde_json::from_str(&request_log_row(None, 502, 0, None))
            .expect("one valid JSON line");
        assert_eq!(bare["usage_seen"], false);
        for key in [
            "prompt_tokens",
            "completion_tokens",
            "cached_tokens",
            "reasoning_tokens",
        ] {
            assert!(bare.get(key).is_none(), "{key} must stay absent, never 0");
        }
        // A usage block without breakdowns: the optional keys stay absent
        // too — a 0 breakdown is indistinguishable from not reported.
        let partial: serde_json::Value = serde_json::from_str(&request_log_row(
            Some("fake-small"),
            200,
            3,
            Some(Usage {
                prompt_tokens: 14,
                completion_tokens: 8,
                reasoning_tokens: 0,
                cached_tokens: 0,
            }),
        ))
        .expect("one valid JSON line");
        assert_eq!(partial["usage_seen"], true);
        assert_eq!(partial["prompt_tokens"], 14);
        assert_eq!(partial["completion_tokens"], 8);
        assert!(partial.get("cached_tokens").is_none());
        assert!(partial.get("reasoning_tokens").is_none());
    }

    #[test]
    fn the_emitted_usage_v1_rows_validate_against_the_shared_contract_schema() {
        // S3 (ontology-hardening T2): `contracts/usage-v1.schema.json` is the
        // machine-checkable form of provider-contract §5, and both emitters'
        // tests validate their real emitted rows against it so the schema and
        // the two logs cannot drift. Validation uses serde_json only — the
        // same facilities the request log itself uses, no new dependency.
        let schema_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/usage-v1.schema.json");
        let schema: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&schema_path)
                .unwrap_or_else(|err| panic!("reading {}: {err}", schema_path.display())),
        )
        .expect("the shared usage/v1 schema is valid JSON");

        // Two real rows from the request log: one whose upstream usage block
        // parsed (usage_seen=true, full breakdowns) and one that carried none
        // (usage_seen=false, token keys absent — never zero-invented).
        // Plus the no-model shape: when the request body named no model the
        // `model` key is simply absent (model_of -> None, request_log_row
        // skips it, serve.rs:2531-2532) — the schema must accept it.
        let rows = [
            request_log_row(
                Some("fake-small"),
                200,
                12,
                Some(Usage {
                    prompt_tokens: 1240,
                    completion_tokens: 312,
                    reasoning_tokens: 96,
                    cached_tokens: 512,
                }),
            ),
            request_log_row(Some("fake-small"), 502, 0, None),
            request_log_row(
                None,
                200,
                7,
                Some(Usage {
                    prompt_tokens: 14,
                    completion_tokens: 8,
                    reasoning_tokens: 0,
                    cached_tokens: 0,
                }),
            ),
            request_log_row(None, 502, 0, None),
        ];
        for line in rows {
            let row: serde_json::Value =
                serde_json::from_str(line.trim()).expect("one valid JSON line");
            validate_usage_v1_row_against_schema(&row, &schema);
        }
    }

    /// Checks one emitted `usage/v1` row against the shared schema: every
    /// `required` key is present, and every declared property the row carries
    /// has the declared type. An unknown declared type fails loudly — the
    /// schema and the checker must not drift apart silently.
    fn validate_usage_v1_row_against_schema(row: &serde_json::Value, schema: &serde_json::Value) {
        let required = schema["required"]
            .as_array()
            .expect("the schema declares a required list");
        for key in required {
            let key = key.as_str().expect("required entries are key names");
            assert!(row.get(key).is_some(), "row is missing required key {key}");
        }
        let properties = schema["properties"]
            .as_object()
            .expect("the schema declares properties");
        for (key, decl) in properties {
            let Some(value) = row.get(key) else { continue };
            let declared = decl["type"]
                .as_str()
                .expect("each property declares a type");
            let matches = match declared {
                "string" => value.is_string(),
                "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
                "boolean" => value.is_boolean(),
                other => panic!("unsupported declared type {other} in the schema"),
            };
            assert!(
                matches,
                "key {key}: row value {value} does not match declared type {declared}"
            );
        }
    }

    #[test]
    fn the_request_log_defaults_under_omlx_and_the_flag_overrides_it() {
        // S2b: without --request-log the durable default resolves under
        // ~/.omlx, so the usage/v1 source exists without configuration.
        assert_eq!(
            resolve_request_log_path(None, Some(Path::new("/fake/home"))),
            Some(PathBuf::from("/fake/home/.omlx/omlx-requests.jsonl"))
        );
        // The explicit flag keeps working and wins over the default (S4).
        assert_eq!(
            resolve_request_log_path(Some("/tmp/custom.jsonl"), Some(Path::new("/fake/home"))),
            Some(PathBuf::from("/tmp/custom.jsonl"))
        );
        // No flag and no HOME: the log stays opt-in (None), never a
        // fabricated path.
        assert_eq!(resolve_request_log_path(None, None), None);
    }

    #[test]
    fn the_request_log_rotates_at_its_size_cap() {
        // S2: the log is bounded — the same discipline and default cap as
        // nan's usage log — and the JSONL record format is unchanged: the
        // rotated file holds one generation (nan's discipline: the `.1`
        // target replaces any previous one), every landed line is one valid
        // JSON row, and nothing failed on the way.
        let scratch = ScratchDir::new("rotate");
        let path = scratch.path("omlx-requests.jsonl");
        let log = RequestLog::open(&path).expect("the log opens");
        let log = log.with_max_bytes(120);
        let rows: Vec<String> = (0..10)
            .map(|i| request_log_row(Some("fake-small"), 200, i, None))
            .collect();
        for row in &rows {
            log.record(row);
        }
        let aside = PathBuf::from(format!("{}.1", path.display()));
        assert!(aside.exists(), "the cap forces a rotation");
        let live = std::fs::read_to_string(&path).expect("the live file reads");
        let rotated = std::fs::read_to_string(aside).expect("the rotated file reads");
        assert!(!live.is_empty() && !rotated.is_empty());
        // Both files are valid JSONL, every landed line is a real row of this
        // log, and the rotated generation never exceeds the cap.
        for line in rotated.lines().chain(live.lines()) {
            let value: serde_json::Value =
                serde_json::from_str(line).expect("every landed line is one JSON row");
            assert!(value.get("status").is_some() && value.get("usage_seen").is_some());
            assert!(
                rows.iter().any(|row| row.trim_end_matches('\n') == line),
                "a landed line is one of this log's rows"
            );
        }
        assert!(std::fs::metadata(&path).expect("live metadata").len() <= 120);
        assert!(rotated.len() <= 120);
        // A healthy rotation loses nothing it was asked to keep.
        assert_eq!(log.write_failures(), 0);
        assert_eq!(log.rotation_failures(), 0);
    }

    #[test]
    fn a_healthy_request_log_appends_without_rotating() {
        // S2 preservation: below the cap the log behaves exactly as today —
        // one file, every line appended in order, no rotated file ever — and
        // a reopened log continues from the existing file's length, so it
        // rotates on the same rule instead of restarting the count.
        let scratch = ScratchDir::new("healthy");
        let path = scratch.path("omlx-requests.jsonl");
        let log = RequestLog::open(&path).expect("the log opens");
        let rows: Vec<String> = (0..5)
            .map(|i| request_log_row(Some("fake-small"), 200, i, None))
            .collect();
        for row in &rows {
            log.record(row);
        }
        assert!(
            !PathBuf::from(format!("{}.1", path.display())).exists(),
            "no rotation below the cap"
        );
        let content = std::fs::read_to_string(&path).expect("the live file reads");
        assert_eq!(content, rows.concat());
        let reopened = RequestLog::open(&path).expect("the log reopens");
        assert_eq!(
            reopened.state.lock().expect("the lock holds").size,
            content.len() as u64
        );
        assert_eq!(reopened.write_failures(), 0);
    }

    #[test]
    fn a_failed_rotation_keeps_the_log_writable_and_counts_the_failure() {
        // S2 + nan's discipline (S1): a rotation that cannot complete must
        // not silence the log — the existing file stays open, the line lands
        // through it, and the absorbed rotation is counted; a later write
        // retries, so the rotation completes once the condition clears.
        let scratch = ScratchDir::new("rotation-failure");
        let path = scratch.path("omlx-requests.jsonl");
        let log = RequestLog::open(&path).expect("the log opens");
        let log = log.with_max_bytes(60);
        let first = request_log_row(Some("fake-small"), 200, 1, None);
        let second = request_log_row(Some("fake-small"), 200, 2, None);
        log.record(&first);
        // Block the rotation: the rotated target exists as a non-empty
        // directory, so the rename cannot complete.
        let aside = PathBuf::from(format!("{}.1", path.display()));
        std::fs::create_dir_all(aside.join("blocker")).expect("the blocker dir");
        log.record(&second);
        // The line landed through the existing file — nothing was lost — and
        // the absorbed rotation is counted.
        let content = std::fs::read_to_string(&path).expect("the live file reads");
        assert_eq!(content, format!("{first}{second}"));
        assert_eq!(log.rotation_failures(), 1);
        assert_eq!(
            log.write_failures(),
            0,
            "an absorbed rotation loses no line"
        );
        // Clear the condition: the next write retries and the rotation
        // completes, moving the absorbed content aside.
        std::fs::remove_dir_all(&aside).expect("the blocker dir is removable");
        let third = request_log_row(Some("fake-small"), 200, 3, None);
        log.record(&third);
        assert!(
            aside.exists(),
            "the retry completes once the condition clears"
        );
        assert_eq!(
            log.rotation_failures(),
            1,
            "the completed retry is not a failure"
        );
        assert_eq!(
            std::fs::read_to_string(aside).expect("the rotated file reads"),
            format!("{first}{second}")
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("the fresh file reads"),
            third
        );
    }

    #[test]
    fn repeated_rotation_failures_shed_instead_of_growing_past_the_cap() {
        // R1-001 (S13a): when rotation keeps failing, the log must not keep
        // appending past its cap without bound. The first failed rotation
        // absorbs the line (S2); every failed rotation after that sheds it —
        // counted in both counters, never appended — so the file stays
        // bounded, and every write still retries: once the condition clears,
        // logging resumes fully and the completed rotation is not counted as
        // a failure (R2-A/R3-A).
        let scratch = ScratchDir::new("rotation-shed");
        let path = scratch.path("omlx-requests.jsonl");
        let log = RequestLog::open(&path).expect("the log opens");
        let log = log.with_max_bytes(60);
        let rows: Vec<String> = (0..10)
            .map(|i| request_log_row(Some("fake-small"), 200, i, None))
            .collect();
        log.record(&rows[0]);
        // Block the rotation: the rotated target exists as a non-empty
        // directory, so the rename cannot complete.
        let aside = PathBuf::from(format!("{}.1", path.display()));
        std::fs::create_dir_all(aside.join("blocker")).expect("the blocker dir");
        // The first failed rotation absorbs the line through the existing
        // file (S2): counted once, nothing lost yet.
        log.record(&rows[1]);
        assert_eq!(log.rotation_failures(), 1);
        assert_eq!(log.write_failures(), 0);
        let content = std::fs::read_to_string(&path).expect("the live file reads");
        assert_eq!(content, format!("{}{}", rows[0], rows[1]));
        // Rotation keeps failing: the file must not grow past the cap without
        // bound — the further lines are shed, counted, and never appended.
        for row in &rows[2..8] {
            log.record(row);
        }
        let content = std::fs::read_to_string(&path).expect("the live file reads");
        assert_eq!(
            content,
            format!("{}{}", rows[0], rows[1]),
            "the shed lines never reached the file"
        );
        assert_eq!(
            std::fs::metadata(&path).expect("live metadata").len(),
            (rows[0].len() + rows[1].len()) as u64,
            "the file stayed bounded: no shed line ever landed"
        );
        assert_eq!(log.rotation_failures(), 7, "1 absorbed + 6 shed rotations");
        assert_eq!(
            log.write_failures(),
            6,
            "every shed line is counted as lost"
        );
        // Once the condition clears, the next write retries and the rotation
        // completes: logging resumes, the absorbed content moves aside, and
        // the completed rotation is not counted as a failure.
        std::fs::remove_dir_all(&aside).expect("the blocker dir is removable");
        log.record(&rows[8]);
        assert!(
            aside.exists(),
            "the retry completes once the condition clears"
        );
        assert_eq!(
            std::fs::read_to_string(aside).expect("the rotated file reads"),
            format!("{}{}", rows[0], rows[1])
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("the fresh file reads"),
            rows[8]
        );
        assert_eq!(
            log.rotation_failures(),
            7,
            "the completed retry is not a failure"
        );
        assert_eq!(log.write_failures(), 6, "the recovered write loses no line");
        // And healthy logging continues after the recovery: the next line
        // rotates again at the cap, as it always did.
        log.record(&rows[9]);
        assert_eq!(
            std::fs::read_to_string(&path).expect("the live file reads"),
            rows[9]
        );
    }

    #[test]
    fn request_log_write_failures_count_and_warn_once_per_episode() {
        // S2: a write failure is never silent — every lost line counts, one
        // warning fires per failure episode (re-armed by the first success),
        // and the counter /stats reports is the same counter.
        let scratch = ScratchDir::new("write-failure");
        let path = scratch.path("omlx-requests.jsonl");
        let log = Arc::new(RequestLog::open(&path).expect("the log opens"));
        let stats =
            ProxyStats::new(None, Arc::new(limiter(2))).with_request_log(Some(Arc::clone(&log)));
        let snap = stats.snapshot();
        assert_eq!(snap["request_log"]["write_failures"], 0);
        assert_eq!(snap["request_log"]["rotation_failures"], 0);
        // One failed append: counted, and the episode opens (the warning
        // fires on this transition only).
        log.note_append_result(Err(std::io::Error::other("disk full")));
        assert_eq!(log.write_failures(), 1);
        assert!(log.warned.load(Ordering::Relaxed), "the episode is open");
        // A second failure inside the same episode: counted, not re-warned.
        log.note_append_result(Err(std::io::Error::other("disk full")));
        assert_eq!(log.write_failures(), 2);
        // A success closes the episode and never uncounts a failure; a later
        // failure opens a new one and warns again.
        log.note_append_result(Ok(()));
        assert!(!log.warned.load(Ordering::Relaxed), "the episode closed");
        assert_eq!(log.write_failures(), 2);
        log.note_append_result(Err(std::io::Error::other("disk full")));
        assert_eq!(log.write_failures(), 3);
        assert!(
            log.warned.load(Ordering::Relaxed),
            "a new episode warns again"
        );
        assert_eq!(stats.snapshot()["request_log"]["write_failures"], 3);
    }

    #[test]
    fn the_stats_request_log_section_is_additive() {
        // The section is present only when a request log is attached: without
        // one, /stats is byte-identical to today, and with one every
        // pre-existing field keeps its own value.
        let snap = ProxyStats::new(None, Arc::new(limiter(2))).snapshot();
        assert!(snap.get("request_log").is_none());
        let scratch = ScratchDir::new("section");
        let log = RequestLog::open(&scratch.path("omlx-requests.jsonl")).expect("the log opens");
        let snap = ProxyStats::new(None, Arc::new(limiter(2)))
            .with_request_log(Some(Arc::new(log)))
            .snapshot();
        assert_eq!(
            snap["request_log"],
            json!({"write_failures": 0, "rotation_failures": 0})
        );
        assert_eq!(snap["requests_served"], 0);
        assert_eq!(snap["errors"], 0);
        assert_eq!(snap["common"]["requests_total"], 0);
    }

    #[test]
    fn the_stats_window_is_bounded_and_averages_the_recent() {
        let stats = proxy_stats(4, None);
        for i in 0..100u64 {
            stats.record(RequestSample {
                ttft_ms: i,
                tok_s: None,
            });
        }
        let snap = stats.snapshot();
        // Only the last 64 samples survive: ttft 36..=99.
        assert_eq!(snap["window"]["count"], 64);
        assert_eq!(snap["window"]["avg_ttft_ms"], json!(68)); // (36+99)/2 = 67.5, rounded
        assert_eq!(snap["window"]["min_ttft_ms"], 36);
        assert_eq!(snap["requests_served"], 0); // record() is window-only
        assert_eq!(snap["limiter"]["in_use"], 0);
        assert_eq!(snap["limiter"]["max_concurrent"], 4);
    }

    #[test]
    fn the_stats_snapshot_is_null_before_any_request() {
        let snap = proxy_stats(16, None).snapshot();
        assert_eq!(snap["requests_served"], 0);
        assert_eq!(snap["errors"], 0);
        assert_eq!(snap["window"]["count"], 0);
        assert!(snap["window"]["avg_ttft_ms"].is_null());
        assert!(snap["window"]["min_ttft_ms"].is_null());
        assert!(snap["window"]["avg_tok_s"].is_null());
    }

    #[test]
    fn backpressure_headers_carry_the_wait_and_the_occupancy() {
        let stats = proxy_stats(4, None);
        stats.in_use.fetch_add(2, Ordering::Relaxed);
        let headers = backpressure_headers(12, &stats);
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("X-Omlx-Queue-Wait-Ms"), Some("12"));
        assert_eq!(header("X-Omlx-Limiter-In-Use"), Some("2/4"));
        // A request that did not queue measures 0; the header is always present.
        assert_eq!(
            backpressure_headers(0, &proxy_stats(16, None))[0],
            ("X-Omlx-Queue-Wait-Ms", "0".to_string())
        );
    }

    /// S3 (audit #3): `/stats` reports the limiter's LIVE effective
    /// concurrency — the same source the admin responses use — not a value
    /// captured at construction. After the runtime setters (what
    /// `/admin/limits` and the adaptive controller call), the snapshot must
    /// reflect the new limits, and the additive `rpm_limit` key must carry
    /// the effective RPM cap.
    #[test]
    fn stats_reports_the_live_effective_limits_not_the_configured_ones() {
        let limiter = Arc::new(limiter(4));
        let stats = ProxyStats::new(None, Arc::clone(&limiter));
        // Baseline: the configured value, no RPM cap yet.
        let snap = stats.snapshot();
        assert_eq!(snap["limiter"]["max_concurrent"], 4);
        assert_eq!(snap["limiter"]["rpm_limit"], serde_json::Value::Null);
        // What /admin/limits and adaptive adaptation do at runtime.
        limiter.set_max_concurrent(9).expect("raise concurrency");
        limiter
            .set_max_requests_per_minute(Some(120))
            .expect("set rpm limit");
        let snap = stats.snapshot();
        assert_eq!(
            snap["limiter"]["max_concurrent"], 9,
            "live effective concurrency, not the configured 4"
        );
        assert_eq!(snap["limiter"]["rpm_limit"], 120);
        // S5: every pre-existing key keeps its name and semantics.
        assert_eq!(snap["limiter"]["in_use"], 0);
        assert_eq!(snap["limiter"]["admitted_total"], 0);
        assert_eq!(snap["limiter"]["shed_total"], 0);
        assert_eq!(snap["limiter"]["timed_out_total"], 0);
        assert_eq!(snap["limiter"]["shadow_blocked_total"], 0);
        assert_eq!(snap["limiter"]["wait_nanos_total"], 0);
        assert!(snap["limiter"]["oldest_wait_ms"].is_null());
        assert_eq!(snap["limiter"]["enforced"], true);
    }

    /// S3 (audit #3): the `X-Omlx-Limiter-In-Use` header carries the same
    /// live in_use/max pair as `/stats`, not the stale configured max.
    #[test]
    fn the_in_use_header_carries_the_live_concurrency() {
        let limiter = Arc::new(limiter(4));
        let stats = ProxyStats::new(None, Arc::clone(&limiter));
        stats.in_use.fetch_add(2, Ordering::Relaxed);
        limiter.set_max_concurrent(8).expect("raise concurrency");
        let headers = backpressure_headers(0, &stats);
        let in_use = headers
            .iter()
            .find(|(key, _)| *key == "X-Omlx-Limiter-In-Use")
            .map(|(_, value)| value.as_str());
        assert_eq!(in_use, Some("2/8"), "live max, the same pair as /stats");
    }

    #[test]
    fn tok_s_averages_only_measurable_samples() {
        let stats = proxy_stats(1, None);
        stats.record(RequestSample {
            ttft_ms: 1,
            tok_s: Some(10.0),
        });
        stats.record(RequestSample {
            ttft_ms: 2,
            tok_s: Some(20.0),
        });
        stats.record(RequestSample {
            ttft_ms: 3,
            tok_s: None,
        });
        let snap = stats.snapshot();
        assert_eq!(snap["window"]["avg_tok_s"], json!(15.0));
    }

    #[test]
    fn tok_s_prefers_usage_and_falls_back_to_the_heuristic() {
        let first = Instant::now();
        let last = first + Duration::from_millis(200);
        // Usage block: completion tokens over the generation wall time.
        let rate = tok_s_of(
            Some(Usage {
                prompt_tokens: 14,
                completion_tokens: 100,
                reasoning_tokens: 0,
                cached_tokens: 0,
            }),
            400,
            Some(first),
            Some(last),
        )
        .expect("measurable");
        assert!((rate - 500.0).abs() < 0.01, "rate was {rate}");
        // No usage: ~4 bytes per token over the body, documented as approximate.
        let rate = tok_s_of(None, 800, Some(first), Some(last)).expect("measurable");
        assert!((rate - 1000.0).abs() < 0.01, "rate was {rate}");
        // A single-chunk answer has no measurable generation time.
        assert_eq!(
            tok_s_of(
                Some(Usage {
                    prompt_tokens: 1,
                    completion_tokens: 5,
                    reasoning_tokens: 0,
                    cached_tokens: 0,
                }),
                20,
                Some(first),
                Some(first)
            ),
            None
        );
        assert_eq!(tok_s_of(None, 20, None, None), None);
    }

    #[test]
    fn token_admission_blocks_until_a_settle_frees_the_budget() {
        let budget = Arc::new(TokenBudget::new(1000));
        let first = budget.reserve(800).expect("first reserve fits");
        let cloned = Arc::clone(&budget);
        let started = Instant::now();
        let second = std::thread::spawn(move || {
            let reservation = cloned.reserve(400).expect("admitted after settle");
            drop(reservation);
        });
        // Give the second thread a moment to block, then settle the first.
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !second.is_finished(),
            "the second reserve must block while the budget is full"
        );
        first.settle(100);
        second.join().expect("the thread must not panic");
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn settle_refunds_the_unused_reserve() {
        let budget = TokenBudget::new(1000);
        let reservation = budget.reserve(900).expect("fits");
        assert_eq!(budget.reserved(), 900);
        reservation.settle(120);
        assert_eq!(budget.reserved(), 120);
        // The freed budget admits the next request immediately.
        let next = budget.reserve(800).expect("admitted after refund");
        assert_eq!(budget.reserved(), 920);
        // A settled reservation detaches: its charge stays in the window
        // until it ages out; an unsettled one is refunded on drop.
        drop(reservation);
        assert_eq!(budget.reserved(), 920);
        drop(next);
        assert_eq!(budget.reserved(), 120);
    }

    #[test]
    fn dropping_a_reservation_never_leaks_it() {
        let budget = TokenBudget::new(1000);
        let reservation = budget.reserve(990).expect("fits");
        drop(reservation);
        assert_eq!(budget.reserved(), 0);
        // A full budget admits again right after the drop.
        let next = budget.reserve(990).expect("admitted after drop");
        drop(next);
    }

    #[test]
    fn an_estimate_beyond_the_whole_budget_is_admitted_unreserved() {
        let budget = TokenBudget::new(100);
        // An estimate that could never fit the window must not block forever.
        assert!(budget.reserve(100).is_none());
        assert!(budget.reserve(500).is_none());
        // Nothing to reserve: no entry.
        assert!(budget.reserve(0).is_none());
        assert_eq!(budget.reserved(), 0);
    }

    /// S4/T4 config drift: the completion reserve is a configured value,
    /// not a literal — the estimate honours whatever reserve it is given,
    /// and the default equals today's 1024.
    #[test]
    fn the_token_estimate_honours_a_configured_completion_reserve() {
        let bare = br#"{"model":"m","messages":[{"role":"user","content":"aa"}]}"#;
        // The default reserve keeps the historical estimate.
        assert_eq!(
            estimate_request_tokens(Some(bare), config::DEFAULT_COMPLETION_RESERVE),
            bare.len() as u64 / 4 + 1024
        );
        // A configured reserve replaces the literal.
        assert_eq!(
            estimate_request_tokens(Some(bare), 4096),
            bare.len() as u64 / 4 + 4096
        );
        // A bodyless request still carries no reservation.
        assert_eq!(estimate_request_tokens(None, 4096), 0);
    }

    /// S4/T4 config drift: the /stats observation window is a configured
    /// value — the window evicts at the configured size, and the default
    /// equals today's 64.
    #[test]
    fn the_stats_window_evicts_at_the_configured_size() {
        let stats = ProxyStats::new(None, Arc::new(limiter(4))).with_stats_window(2);
        for _ in 0..5 {
            stats.record(RequestSample {
                ttft_ms: 1,
                tok_s: None,
            });
        }
        let snap = stats.snapshot();
        assert_eq!(
            snap["window"]["count"], 2,
            "the window keeps the configured size"
        );
        // The default equals the historical literal.
        let stats = ProxyStats::new(None, Arc::new(limiter(4)));
        for _ in 0..70 {
            stats.record(RequestSample {
                ttft_ms: 1,
                tok_s: None,
            });
        }
        let snap = stats.snapshot();
        assert_eq!(snap["window"]["count"], 64, "the default window is 64");
    }

    /// S4/T4 config drift: the pressure references and signal weights are
    /// configured values — the scoring honours whatever refs and weights
    /// it is given, and the defaults equal today's literals.
    #[test]
    fn the_pressure_scoring_honours_configured_references_and_weights() {
        let sample = PressureSample {
            gpu_utilization_percent: Some(50.0),
            ..PressureSample::default()
        };
        // The queue reference maps the oldest wait onto [0,1]: 2500 ms at a
        // 5000 ms reference is 0.5; at a 1000 ms reference it clamps to 1.0.
        let signals = pressure_signals(&sample, 0, 8, Some(2_500), None, 5_000.0, 1_000.0);
        assert!((signals.queue.expect("queue is measurable") - 0.5).abs() < 1e-9);
        let signals = pressure_signals(&sample, 0, 8, Some(2_500), None, 1_000.0, 1_000.0);
        assert!((signals.queue.expect("queue is measurable") - 1.0).abs() < 1e-9);
        // The throughput reference: 500 tok/s at a 1000 tok/s reference is 0.5.
        let signals = pressure_signals(&sample, 0, 8, None, Some(500.0), 5_000.0, 1_000.0);
        assert!((signals.throughput.expect("throughput is measurable") - 0.5).abs() < 1e-9);
        // A custom weight set scores accordingly: gpu-only with weight 1.0.
        let signals = pressure_signals(&sample, 0, 8, None, None, 5_000.0, 1_000.0);
        let score = pressure_score(&signals, [1.0, 0.0, 0.0, 0.0, 0.0, 0.0])
            .expect("a score with a signal present");
        assert!((score - 0.5).abs() < 1e-9, "score was {score}");
        // The default weights equal the historical literal.
        assert_eq!(
            AdaptiveConfig::default().signal_weights,
            [0.25, 0.2, 0.2, 0.2, 0.1, 0.05]
        );
    }

    #[test]
    fn the_token_estimate_is_chars_over_four_plus_max_tokens() {
        // Body at ~4 bytes per token plus the request's max_tokens.
        let body =
            br#"{"model":"m","messages":[{"role":"user","content":"aaaa"}],"max_tokens":64}"#;
        assert_eq!(
            estimate_request_tokens(Some(body), DEFAULT_COMPLETION_RESERVE),
            body.len() as u64 / 4 + 64
        );
        // No max_tokens: the documented fallback.
        let bare = br#"{"model":"m","messages":[{"role":"user","content":"aa"}]}"#;
        assert_eq!(
            estimate_request_tokens(Some(bare), DEFAULT_COMPLETION_RESERVE),
            bare.len() as u64 / 4 + DEFAULT_COMPLETION_RESERVE
        );
        // Unparseable body: still the chars/4 heuristic plus the fallback.
        let junk = b"not json";
        assert_eq!(
            estimate_request_tokens(Some(junk), DEFAULT_COMPLETION_RESERVE),
            junk.len() as u64 / 4 + DEFAULT_COMPLETION_RESERVE
        );
        // A bodyless request (GET /models) carries no reservation.
        assert_eq!(estimate_request_tokens(None, DEFAULT_COMPLETION_RESERVE), 0);
    }

    #[test]
    fn the_token_estimate_scans_max_tokens_without_a_full_parse() {
        // A large valid body whose max_tokens sits at the end: the scan
        // answers exactly what the full parse would.
        let filler = "a".repeat(1_000_000);
        let body =
            format!(r#"{{"model":"m","messages":["{filler}"],"max_tokens":64}}"#).into_bytes();
        assert_eq!(scan_max_tokens(&body), MaxTokensScan::Found(64));
        assert_eq!(
            estimate_request_tokens(Some(&body), DEFAULT_COMPLETION_RESERVE),
            body.len() as u64 / 4 + 64
        );
        // The key absent anywhere: no parse, the documented fallback.
        let no_key = format!(r#"{{"model":"m","messages":["{filler}"]}}"#).into_bytes();
        assert_eq!(scan_max_tokens(&no_key), MaxTokensScan::Absent);
        assert_eq!(
            estimate_request_tokens(Some(&no_key), DEFAULT_COMPLETION_RESERVE),
            no_key.len() as u64 / 4 + DEFAULT_COMPLETION_RESERVE
        );
        // Key present with a non-numeric value: ambiguous, the full parse
        // decides (and finds no integer, so the fallback stands).
        let stringy = br#"{"max_tokens":"64"}"#;
        assert_eq!(scan_max_tokens(stringy), MaxTokensScan::Ambiguous);
        assert_eq!(
            estimate_request_tokens(Some(stringy), DEFAULT_COMPLETION_RESERVE),
            stringy.len() as u64 / 4 + DEFAULT_COMPLETION_RESERVE
        );
        // The key trapped inside a string value is not the key: the scan stays
        // out of strings, and the real top-level key still wins.
        let trapped = br#"{"messages":["\"max_tokens\": 99"],"max_tokens":8}"#;
        assert_eq!(
            estimate_request_tokens(Some(trapped), DEFAULT_COMPLETION_RESERVE),
            trapped.len() as u64 / 4 + 8
        );
        // A nested max_tokens (inside a tool schema) is not the top-level one.
        let nested = br#"{"tools":[{"function":{"parameters":{"max_tokens":5}}}],"max_tokens":7}"#;
        assert_eq!(
            estimate_request_tokens(Some(nested), DEFAULT_COMPLETION_RESERVE),
            nested.len() as u64 / 4 + 7
        );
        // Junk: absent, the fallback, never a crash.
        let junk = b"not json";
        assert_eq!(
            estimate_request_tokens(Some(junk), DEFAULT_COMPLETION_RESERVE),
            junk.len() as u64 / 4 + DEFAULT_COMPLETION_RESERVE
        );
        assert_eq!(estimate_request_tokens(None, DEFAULT_COMPLETION_RESERVE), 0);
    }

    #[test]
    fn the_token_estimate_never_under_reserves_a_duplicated_max_tokens() {
        // A valid JSON body that repeats `max_tokens` at the top level: the
        // server may honour the later occurrence, so the estimate must cover
        // the larger one, not just the first.
        let body = br#"{"model":"m","messages":["a"],"max_tokens":64,"max_tokens":4096}"#;
        assert_eq!(
            estimate_request_tokens(Some(body), DEFAULT_COMPLETION_RESERVE),
            body.len() as u64 / 4 + 4096
        );
        // The mirrored order: the authoritative parse honours the last
        // occurrence (64), so the estimate must match exactly, not reserve
        // the first occurrence's 4096.
        let mirrored = br#"{"model":"m","messages":["a"],"max_tokens":4096,"max_tokens":64}"#;
        assert_eq!(
            estimate_request_tokens(Some(mirrored), DEFAULT_COMPLETION_RESERVE),
            mirrored.len() as u64 / 4 + 64
        );
        // A duplicate whose later value is not a bare number is still only
        // the full parse's call (it finds no integer, so the fallback stands).
        let stringy = br#"{"max_tokens":64,"max_tokens":"4096"}"#;
        assert_eq!(
            estimate_request_tokens(Some(stringy), DEFAULT_COMPLETION_RESERVE),
            stringy.len() as u64 / 4 + DEFAULT_COMPLETION_RESERVE
        );
    }

    /// S6: the token estimate one forwarded request reserves reads the
    /// request's one parse of the body — the model name, the estimate and
    /// the clamp decision all come from the same parse — so the estimate
    /// never re-reads the body: chars/4 plus the parsed top-level
    /// `max_tokens`, or the completion reserve when the parse carries none.
    #[test]
    fn the_token_estimate_reads_the_max_tokens_from_the_one_parse() {
        let reserve = DEFAULT_COMPLETION_RESERVE;
        // A parsed body carrying a top-level max_tokens: chars/4 plus it.
        let body =
            br#"{"model":"m","messages":[{"role":"user","content":"aaaa"}],"max_tokens":64}"#;
        let parsed: serde_json::Value = serde_json::from_slice(body).expect("valid JSON");
        assert_eq!(
            parsed_estimate(Some(body), Some(&parsed), reserve),
            body.len() as u64 / 4 + 64
        );
        // A parsed body without max_tokens: the documented fallback.
        let bare = br#"{"model":"m","messages":[{"role":"user","content":"aa"}]}"#;
        let parsed: serde_json::Value = serde_json::from_slice(bare).expect("valid JSON");
        assert_eq!(
            parsed_estimate(Some(bare), Some(&parsed), reserve),
            bare.len() as u64 / 4 + reserve
        );
        // A configured reserve replaces the literal.
        assert_eq!(
            parsed_estimate(Some(bare), Some(&parsed), 4096),
            bare.len() as u64 / 4 + 4096
        );
        // A duplicated max_tokens: the parse honours the last occurrence, so
        // the estimate matches it exactly (never under-reserves the first).
        let duplicated = br#"{"model":"m","messages":["a"],"max_tokens":64,"max_tokens":4096}"#;
        let parsed: serde_json::Value = serde_json::from_slice(duplicated).expect("valid JSON");
        assert_eq!(
            parsed_estimate(Some(duplicated), Some(&parsed), reserve),
            duplicated.len() as u64 / 4 + 4096
        );
        // A non-integer max_tokens: no integer in the parse, the fallback.
        let stringy = br#"{"max_tokens":"64"}"#;
        let parsed: serde_json::Value = serde_json::from_slice(stringy).expect("valid JSON");
        assert_eq!(
            parsed_estimate(Some(stringy), Some(&parsed), reserve),
            stringy.len() as u64 / 4 + reserve
        );
        // A nested max_tokens is not the top-level one: the parse finds none.
        let nested = br#"{"tools":[{"function":{"parameters":{"max_tokens":5}}}],"max_tokens":7}"#;
        let parsed: serde_json::Value = serde_json::from_slice(nested).expect("valid JSON");
        assert_eq!(
            parsed_estimate(Some(nested), Some(&parsed), reserve),
            nested.len() as u64 / 4 + 7
        );
        // An unparseable body has no parse: the chars/4 scan answers it,
        // exactly as the estimate always did for it.
        let junk = b"not json";
        assert_eq!(
            parsed_estimate(Some(junk), None, reserve),
            junk.len() as u64 / 4 + reserve
        );
        // The scan fallback keeps the lexical max_tokens an unparseable body
        // carries — the estimate today's code gives it.
        let lexical = br#"{"max_tokens": 4096} trailing junk"#;
        assert_eq!(
            parsed_estimate(Some(lexical), None, reserve),
            lexical.len() as u64 / 4 + 4096
        );
        // A bodyless request (GET /models) carries no reservation.
        assert_eq!(parsed_estimate(None, None, reserve), 0);
    }

    #[test]
    fn the_request_line_rejects_control_bytes_spaces_and_bad_methods() {
        assert!(validate_request_line("POST", "/v1/chat/completions?x=1&a=b%20~a_b-c.d").is_ok());
        assert!(validate_request_line("GET", "/healthz").is_ok());
        // A control byte in the target: an injection attempt through the
        // request line, exactly what parse_request_head lets through.
        let head =
            http::parse_request_head("POST /v1/a\u{1}Evil HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        assert!(validate_request_line(&head.method, &head.path).is_err());
        assert!(
            validate_request_line("POST", "/v1/a b").is_err(),
            "spaces are out"
        );
        assert!(
            validate_request_line("POST", "v1/chat").is_err(),
            "targets start with /"
        );
        assert!(validate_request_line("POST", "").is_err());
        // The method is an uppercase ASCII token only.
        assert!(validate_request_line("get", "/x").is_err());
        assert!(validate_request_line("GE\u{1}T", "/x").is_err());
        assert!(validate_request_line("", "/x").is_err());
        assert!(validate_request_line(&"P".repeat(17), "/x").is_err());
    }

    #[test]
    fn a_429_carries_the_upstreams_retry_after_through() {
        let limited = http::ResponseHead {
            status: 429,
            headers: vec![("retry-after".to_string(), "30".to_string())],
        };
        assert_eq!(
            passthrough_headers(&limited),
            vec![("Retry-After", "30".to_string())]
        );
        // No header: nothing to pass through.
        let bare = http::ResponseHead {
            status: 429,
            headers: Vec::new(),
        };
        assert!(passthrough_headers(&bare).is_empty());
        // Other statuses keep their shape even with the header present.
        let ok = http::ResponseHead {
            status: 200,
            headers: vec![("retry-after".to_string(), "30".to_string())],
        };
        assert!(passthrough_headers(&ok).is_empty());
    }

    /// S3: the whole retry rule for upstream statuses — the 5xx range
    /// except 501/505 (the permanent-defect pair), and never a 4xx such as
    /// 429 (the proxy forwards the upstream's Retry-After instead).
    #[test]
    fn the_retry_rule_covers_the_5xx_range_except_501_and_505() {
        for status in [500u16, 502, 503, 504, 599] {
            assert!(retryable_upstream_status(status), "{status} is retryable");
        }
        for status in [501u16, 505] {
            assert!(
                !retryable_upstream_status(status),
                "{status} names a permanent defect: never retried"
            );
        }
        for status in [200u16, 400, 404, 429, 499] {
            assert!(
                !retryable_upstream_status(status),
                "{status} is not an upstream failure the proxy absorbs"
            );
        }
    }

    /// S3 (ODD jai-inference-audit-2026-12-20): the deterministic validity
    /// rule the retry gate applies to the inbound `Idempotency-Key` —
    /// present, non-empty, at most 255 bytes, every byte visible ASCII
    /// (0x21..=0x7E). The shapes a real server's parser cannot deliver
    /// (CR/LF, NUL, control characters, DEL) are pinned here.
    #[test]
    fn the_idempotency_key_validity_rule_is_deterministic() {
        for value in ["a", "!", "~", &"k".repeat(255), "abc-123.456_XYZ"] {
            assert!(valid_idempotency_key(value), "{value:?} must be valid");
        }
        for value in [
            "",
            &"k".repeat(256),
            "test key",
            "test\tkey",
            "test\rkey",
            "test\nkey",
            "test\r\nX-Injected: 1",
            "test\x00key",
            "test\x01key",
            "test\x7fkey",
            "ключ-001",
            "héllo",
        ] {
            assert!(!valid_idempotency_key(value), "{value:?} must be invalid");
        }
    }

    /// S3: the transport-failure classification — the connection-level
    /// failures are retried; the proxy's own deadlines and a client
    /// departure are not (nan's header-deadline exclusion).
    #[test]
    fn the_transport_classification_retries_only_connection_level_failures() {
        for err in [
            "cannot reach 127.0.0.1:8000: connection refused (is OMLX running?)",
            "cannot resolve nope: bad address",
            "sending request to 127.0.0.1:8000: broken pipe",
            "reading response head: connection closed before status line",
            "reading response head: Connection reset by peer (os error 54)",
        ] {
            assert!(retry_transport_failure(err), "retryable: {err}");
        }
        for err in [
            "reading response head: client disconnected while waiting for the upstream",
            "reading response head: timed out",
            "reading response head: operation timed out",
            "reading response head: malformed response head",
            "reading response head: response head too large",
        ] {
            assert!(!retry_transport_failure(err), "single-attempt: {err}");
        }
    }

    /// S3: the capped exponential backoff with full jitter — the first
    /// attempt waits under the base, later attempts stay under the cap, and
    /// the wait is never negative.
    #[test]
    fn the_backoff_stays_within_its_bounds() {
        let base = Duration::from_millis(250);
        let max = Duration::from_secs(2);
        for attempt in 1..=8 {
            let wait = backoff_delay(attempt, base, max);
            assert!(wait < base.max(max), "attempt {attempt} waited {wait:?}");
            let bound = base
                .saturating_mul(2u32.pow((attempt - 1).min(16) as u32))
                .min(max);
            assert!(
                wait <= bound,
                "attempt {attempt} waited {wait:?} > {bound:?}"
            );
        }
    }

    /// S3: an upstream `Retry-After` in whole seconds is honoured and
    /// capped; a negative value waits zero; an unreadable value falls back
    /// to the backoff (None).
    #[test]
    fn the_retry_after_is_honoured_and_capped() {
        let cap = Duration::from_secs(30);
        let head = |value: &str| http::ResponseHead {
            status: 503,
            headers: vec![("retry-after".to_string(), value.to_string())],
        };
        assert_eq!(
            retry_after_wait(&head("1"), cap),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            retry_after_wait(&head("-5"), cap),
            Some(Duration::ZERO),
            "a negative value waits zero"
        );
        assert_eq!(
            retry_after_wait(&head("999"), cap),
            Some(cap),
            "the cap bounds the wait"
        );
        assert_eq!(retry_after_wait(&head("garbage"), cap), None);
        let bare = http::ResponseHead {
            status: 503,
            headers: Vec::new(),
        };
        assert_eq!(retry_after_wait(&bare, cap), None);
    }

    /// S4: the backoff wait aborts at once when the client left, and runs
    /// to the deadline for a live client.
    #[test]
    fn the_backoff_wait_aborts_on_a_client_disconnect() {
        let mut gone = || true;
        assert!(!wait_for_retry(Duration::from_secs(30), &mut gone));
        let mut alive = || false;
        let start = Instant::now();
        assert!(wait_for_retry(Duration::from_millis(60), &mut alive));
        assert!(
            start.elapsed() >= Duration::from_millis(50),
            "the wait ran to its deadline"
        );
    }

    /// S3/S4: the retry counters are additive /stats fields — present from
    /// the first snapshot, zero before any retry, and every pre-existing
    /// field keeps its own value.
    #[test]
    fn the_stats_snapshot_carries_the_retry_counters() {
        let stats = proxy_stats(4, None);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot["upstream_retries"], serde_json::json!(0));
        assert_eq!(snapshot["retry_exhausted"], serde_json::json!(0));
        // The pre-existing fields are untouched by the addition.
        assert_eq!(snapshot["requests_served"], serde_json::json!(0));
        assert!(snapshot.get("common").is_some());
        stats.upstream_retries.fetch_add(2, Ordering::Relaxed);
        stats.retry_exhausted.fetch_add(1, Ordering::Relaxed);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot["upstream_retries"], serde_json::json!(2));
        assert_eq!(snapshot["retry_exhausted"], serde_json::json!(1));
    }

    #[test]
    fn the_stats_snapshot_reports_the_token_budget() {
        let budget = Arc::new(TokenBudget::new(1600));
        let stats = proxy_stats(16, Some(Arc::clone(&budget)));
        let snap = stats.snapshot();
        assert_eq!(snap["tokens"]["max_tokens_per_minute"], 1600);
        assert_eq!(snap["tokens"]["reserved"], 0);
        let reservation = budget.reserve(300).expect("fits");
        assert_eq!(stats.snapshot()["tokens"]["reserved"], 300);
        reservation.settle(42);
        assert_eq!(stats.snapshot()["tokens"]["reserved"], 42);
        drop(reservation);
        // Without a budget the section reports disabled.
        let snap = proxy_stats(16, None).snapshot();
        assert!(snap["tokens"]["max_tokens_per_minute"].is_null());
        assert_eq!(snap["tokens"]["reserved"], 0);
    }

    /// S3: cumulative token accounting — the usage a served request settles
    /// accumulates into the /stats `tokens` counters, counting what was
    /// actually served (the parsed usage block, including the reasoning and
    /// cached breakdowns), consistent with the request-log row semantics.
    /// S8: every pre-existing field keeps its own value.
    #[test]
    fn a_served_request_accumulates_its_usage_into_the_stats_counters() {
        let payload = b"{\"choices\":[],\"usage\":{\"prompt_tokens\":14,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":12},\"completion_tokens_details\":{\"reasoning_tokens\":3}}}";
        let stub_port = start_stub_upstream_with_payload(payload);
        let config = test_config(stub_port);
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(2)
                .slot_ttl(Duration::from_secs(600))
                .try_build()
                .expect("valid test configuration"),
        );
        let stats = Arc::new(ProxyStats::new(None, Arc::new(limiter.clone())));
        let (mut client, server) = client_pair();
        let limiter = Arc::new(limiter);
        let route_limiter = Arc::clone(&limiter);
        let route_stats = Arc::clone(&stats);
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &route_stats,
                None,
                None,
            )
        });

        let (status, _headers, body) = post_request(&mut client, r#"{"model":"m","messages":[]}"#);
        assert_eq!(status, 200, "the stub answers through the proxy: {body}");
        route_handle
            .join()
            .expect("the route thread must not panic")
            .expect("the route succeeds");

        let snap = stats.snapshot();
        let tokens = &snap["tokens"];
        assert_eq!(tokens["prompt_tokens_total"], 14);
        assert_eq!(tokens["completion_tokens_total"], 8);
        assert_eq!(tokens["reasoning_tokens_total"], 3);
        assert_eq!(tokens["cached_tokens_total"], 12);
        // S8: the existing fields keep their own values.
        assert_eq!(tokens["reserved"], 0);
        assert!(tokens["max_tokens_per_minute"].is_null());
        assert_eq!(snap["requests_served"], 1);
        assert_eq!(snap["errors"], 0);
    }

    /// S3: the cumulative counters count what was actually served/settled —
    /// the parsed usage block — not the reserved budget: with a token budget
    /// enabled the settled reservation charges the prompt estimate plus the
    /// completion, while the counters charge the usage's own prompt total.
    #[test]
    fn the_cumulative_counters_count_served_usage_not_reserved_budget() {
        let payload = b"{\"choices\":[],\"usage\":{\"prompt_tokens\":14,\"completion_tokens\":8}}";
        let stub_port = start_stub_upstream_with_payload(payload);
        let config = test_config(stub_port);
        let budget = Arc::new(TokenBudget::new(10_000));
        let stats = Arc::new(proxy_stats(2, Some(Arc::clone(&budget))));
        let (mut client, server) = client_pair();
        let limiter = Arc::new(limiter(2));
        let route_limiter = Arc::clone(&limiter);
        let route_stats = Arc::clone(&stats);
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &route_stats,
                Some(&*budget),
                None,
            )
        });

        let body = r#"{"model":"m","messages":[]}"#;
        let (status, _headers, body_text) = post_request(&mut client, body);
        assert_eq!(
            status, 200,
            "the stub answers through the proxy: {body_text}"
        );
        route_handle
            .join()
            .expect("the route thread must not panic")
            .expect("the route succeeds");

        let snap = stats.snapshot();
        let tokens = &snap["tokens"];
        // The settled reservation charges the chars/4 prompt estimate plus
        // the real completion; the counters charge the parsed usage.
        let estimate = heuristic_tokens(body.len() as u64);
        assert_eq!(tokens["reserved"], estimate + 8);
        assert_eq!(tokens["prompt_tokens_total"], 14);
        assert_eq!(tokens["completion_tokens_total"], 8);
        // No reasoning/cached breakdowns in the usage block: zero, never null.
        assert_eq!(tokens["reasoning_tokens_total"], 0);
        assert_eq!(tokens["cached_tokens_total"], 0);
    }

    /// S3: a served request whose upstream sent no usage block counts
    /// nothing cumulative — the heuristic fallback has no usage to count,
    /// exactly like the request-log row that omits the token keys.
    #[test]
    fn a_served_request_without_a_usage_block_counts_nothing_cumulative() {
        let stub_port = start_stub_upstream();
        let config = test_config(stub_port);
        let stats = Arc::new(ProxyStats::new(None, Arc::new(limiter(2))));
        let (mut client, server) = client_pair();
        let limiter = Arc::new(limiter(2));
        let route_limiter = Arc::clone(&limiter);
        let route_stats = Arc::clone(&stats);
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &route_stats,
                None,
                None,
            )
        });
        let (status, _headers, body) = post_request(&mut client, r#"{"model":"m"}"#);
        assert_eq!(status, 200, "the stub answers through the proxy: {body}");
        route_handle
            .join()
            .expect("the route thread must not panic")
            .expect("the route succeeds");

        let snap = stats.snapshot();
        let tokens = &snap["tokens"];
        assert_eq!(tokens["prompt_tokens_total"], 0);
        assert_eq!(tokens["completion_tokens_total"], 0);
        assert_eq!(tokens["reasoning_tokens_total"], 0);
        assert_eq!(tokens["cached_tokens_total"], 0);
        assert_eq!(snap["requests_served"], 1);
    }

    /// The connection bound refuses deterministically: beyond the limit a
    /// connection gets no slot (None), and a dropped guard frees one slot
    /// for the next connection. No sleeps involved.
    #[test]
    fn the_connection_gate_refuses_beyond_its_limit_and_frees_on_drop() {
        let gate = Arc::new(ConnGate::new(1));
        let first = gate.try_enter().expect("the first connection enters");
        assert!(
            gate.try_enter().is_none(),
            "the second connection must be refused while one is live"
        );
        drop(first);
        assert!(
            gate.try_enter().is_some(),
            "a dropped connection frees its slot"
        );
    }

    /// The gate admits exactly the limit live at once and refuses the next
    /// while they are held: each thread holds its guard until the main
    /// thread collects it, so no timing is involved.
    #[test]
    fn the_connection_gate_refuses_the_next_connection_while_the_limit_is_held() {
        let gate = Arc::new(ConnGate::new(4));
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..4 {
            let gate = Arc::clone(&gate);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let guard = gate.try_enter().expect("the first four are admitted");
                tx.send(guard).expect("the guard reaches the main thread");
            });
        }
        drop(tx);
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(rx.recv().expect("a guard from each thread"));
        }
        assert_eq!(gate.live(), 4);
        assert!(
            gate.try_enter().is_none(),
            "the fifth connection must be refused while four are held"
        );
        drop(held);
        assert_eq!(gate.live(), 0, "every guard was dropped");
        assert!(
            gate.try_enter().is_some(),
            "a freed slot admits the next connection"
        );
    }

    // ── S8/S9: the IETF draft-12 rate-limit headers on proxied responses
    // and on the proxy's own refusals, exact and absent when RPM is off ──

    /// A test `Config` pointed at a stub upstream on `stub_port`: everything
    /// the route reads except the endpoint is defaults or unused.
    fn test_config(stub_port: u16) -> Config {
        Config {
            base_url: format!("http://127.0.0.1:{stub_port}/v1"),
            endpoint: crate::config::Endpoint {
                host: "127.0.0.1".to_string(),
                port: stub_port,
                path: "/v1".to_string(),
            },
            api_key: None,
            base_url_source: "test".to_string(),
            api_key_source: "test".to_string(),
            config_file: None,
            model: None,
            paths: crate::config::Paths::default(),
            limits: crate::config::Limits::default(),
            serve: crate::config::ServeConfig::default(),
        }
    }

    /// A stub upstream answering the next request with a small JSON body
    /// (close-delimited), on an ephemeral loopback port. The request head and
    /// body are consumed so the proxy's write side never fails.
    fn start_stub_upstream() -> u16 {
        start_stub_upstream_with_payload(b"{\"ok\":true}")
    }

    /// Like `start_stub_upstream`, answering with a fixed `payload` instead
    /// of the default `{"ok":true}` body — for the tests that need the
    /// upstream to carry a usage block.
    fn start_stub_upstream_with_payload(payload: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
        let port = listener.local_addr().expect("the stub port").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
                    let mut line = String::new();
                    let mut content_length = 0usize;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            if name.trim().eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    let _ = reader.read_exact(&mut body);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        )
                        .as_bytes(),
                    );
                    let _ = stream.write_all(payload);
                    let _ = stream.flush();
                });
            }
        });
        port
    }

    /// A connected client/server stream pair: the test writes the request on
    /// the client side, `route` runs on the server side.
    fn client_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the pair binds");
        let addr = listener.local_addr().expect("the pair addr");
        let client = TcpStream::connect(addr).expect("the pair connects");
        let (server, _) = listener.accept().expect("the pair accepts");
        (client, server)
    }

    /// Reads a whole response (close-delimited) into status, headers and body.
    fn read_response(stream: &TcpStream) -> (u16, Vec<(String, String)>, String) {
        let mut reader = BufReader::new(stream.try_clone().expect("the client clones"));
        let mut line = String::new();
        let mut status = 0u16;
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut first = true;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
            if trimmed.is_empty() {
                break;
            }
            if first {
                status = trimmed
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                first = false;
            } else if let Some((name, value)) = trimmed.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        let mut body = String::new();
        let _ = reader.read_to_string(&mut body);
        (status, headers, body)
    }

    fn header_of<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// POST one body to the proxy-side stream and read the whole response.
    fn post_request(client: &mut TcpStream, body: &str) -> (u16, Vec<(String, String)>, String) {
        let _ = client.write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        );
        let _ = client.flush();
        read_response(client)
    }

    /// A stub upstream answering every request with `{"ok":true}` and
    /// recording each request body it received, in order (S6: the request
    /// path tests assert what was forwarded).
    fn start_recording_stub() -> (u16, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
        let port = listener.local_addr().expect("the stub port").port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
                    let mut line = String::new();
                    let mut content_length = 0usize;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            if name.trim().eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    let _ = reader.read_exact(&mut body);
                    let _ = tx.send(String::from_utf8_lossy(&body).to_string());
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                          Content-Length: 9\r\nConnection: close\r\n\r\n{\"ok\":true}",
                    );
                    let _ = stream.flush();
                });
            }
        });
        (port, rx)
    }

    /// Runs one request through the real request path: `route` on a server
    /// stream with the given request log attached, the body posted from the
    /// client side, the response read and the route thread joined.
    fn route_once(
        stub_port: u16,
        log_path: &Path,
        body: &str,
    ) -> (u16, Vec<(String, String)>, String) {
        let config = test_config(stub_port);
        let limiter = limiter(2);
        let stats = Arc::new(proxy_stats(2, None));
        let log = RequestLog::open(log_path).expect("the log opens");
        let (mut client, server) = client_pair();
        let route_limiter = Arc::new(limiter);
        let route_stats = Arc::clone(&stats);
        let handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                Some(&log),
                &route_stats,
                None,
                None,
            )
        });
        let result = post_request(&mut client, body);
        handle
            .join()
            .expect("the route thread must not panic")
            .expect("the route succeeds");
        result
    }

    /// S6: the single-parse request path keeps every observable effect — the
    /// request log row carries the model the one parse found (or no model
    /// key for an unparseable body), and a request body is forwarded
    /// untouched. Driven through the real request path with a recording stub
    /// and a real request log.
    #[test]
    fn the_single_parse_path_keeps_the_log_row_and_forwarding_effects() {
        let (stub_port, seen) = start_recording_stub();
        let dir = std::env::temp_dir().join(format!(
            "omlx-single-parse-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("the temp dir is created");
        let log_path = dir.join("requests.jsonl");

        // Phase 1: a qwen4 request with an explicit max_tokens — forwarded
        // byte for byte (no clamp, no refusal), and the log row names the
        // model the one parse found.
        let body =
            r#"{"model":"qwen4","messages":[{"role":"user","content":"hi"}],"max_tokens":300000}"#;
        let (status, _headers, resp) = route_once(stub_port, &log_path, body);
        assert_eq!(status, 200, "the request is forwarded: {resp}");
        let forwarded = seen
            .recv_timeout(Duration::from_secs(5))
            .expect("the stub records the forwarded body");
        assert_eq!(
            forwarded, body,
            "the request is forwarded byte for byte, max_tokens untouched"
        );

        // Phase 2: an unparseable body — no model key in the log row, and
        // the body is forwarded untouched.
        let junk = "not json at all";
        let (status, _headers, resp) = route_once(stub_port, &log_path, junk);
        assert_eq!(
            status, 200,
            "an unparseable body is forwarded, not refused: {resp}"
        );
        let forwarded = seen
            .recv_timeout(Duration::from_secs(5))
            .expect("the stub records the forwarded body");
        assert_eq!(
            forwarded, junk,
            "the unparseable body passes through byte for byte"
        );

        // The log rows: the qwen4 request names qwen4, the unparseable
        // one carries no model key.
        let lines = std::fs::read_to_string(&log_path).expect("the log is readable");
        let rows: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).expect("one valid JSON row"))
            .collect();
        assert_eq!(rows.len(), 2, "one row per request");
        assert_eq!(rows[0]["status"], 200);
        assert_eq!(
            rows[0]["model"], "qwen4",
            "the log row names the parsed model"
        );
        assert!(
            rows[1].get("model").is_none(),
            "an unparseable body logs no model"
        );
        assert_eq!(rows[1]["status"], 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// S8/S9: a proxied response carries the exact draft-12 headers on top of
    /// the existing backpressure headers: the policy names the adapter's RPM
    /// policy (q = limit, w = window seconds) and the report carries the
    /// current remaining budget (r) and the reset edge (t), which the grant
    /// this very request made already moved.
    #[test]
    fn the_proxied_response_carries_the_rate_limit_headers() {
        let stub_port = start_stub_upstream();
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(2)
                .slot_ttl(Duration::from_secs(600))
                .max_requests_per_minute(5)
                .try_build()
                .expect("valid test configuration"),
        );
        let config = test_config(stub_port);
        let stats = ProxyStats::new(None, Arc::new(limiter.clone()));
        let (mut client, server) = client_pair();
        let limiter = Arc::new(limiter);
        let route_limiter = Arc::clone(&limiter);
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &stats,
                None,
                None,
            )
        });

        let (status, headers, body) = post_request(&mut client, r#"{"model":"m","messages":[]}"#);
        assert_eq!(status, 200, "the stub answers through the proxy: {body}");
        assert_eq!(
            header_of(&headers, "ratelimit-policy"),
            Some("\"omlx-rpm\";q=5;w=60"),
            "the policy states q = limit and w = window seconds"
        );
        assert_eq!(
            header_of(&headers, "ratelimit"),
            Some("\"omlx-rpm\";r=4;t=60"),
            "the report carries r = remaining (the grant already spent one) \
             and t = the reset edge in whole seconds"
        );
        // The existing backpressure headers stay.
        assert!(header_of(&headers, "x-omlx-queue-wait-ms").is_some());
        assert_eq!(header_of(&headers, "x-omlx-limiter-in-use"), Some("1/2"));
        assert_eq!(header_of(&headers, "retry-after"), None);
        assert!(body.contains("{\"ok\":true}"), "the body passes through");
        route_handle
            .join()
            .expect("the route thread must not panic")
            .expect("the route succeeds");
    }

    /// S1/T3 (gateway-control-dashboard): a client-supplied `priority` field
    /// rides the request body through the proxy byte for byte. The proxy
    /// accepts it, never parses it for admission, and never reorders, sheds
    /// or times requests differently because of it: the admission counters a
    /// prioritized request produces are exactly the ones an unprioritized
    /// request produces.
    #[test]
    fn a_client_supplied_priority_field_is_forwarded_byte_identical_and_inert() {
        // A stub that captures every request body it receives.
        let captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
        let port = listener.local_addr().expect("the stub port").port();
        let sink = Arc::clone(&captured);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
                    let head = match http::read_request_head(&mut reader) {
                        Ok(head) => head,
                        Err(_) => return,
                    };
                    let length = head
                        .header("content-length")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; length];
                    let _ = reader.read_exact(&mut body);
                    sink.lock().expect("the capture locks").push(body);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                    );
                    let _ = stream.flush();
                });
            }
        });

        let limiter = limiter(2);
        let config = Arc::new(test_config(port));
        let stats = Arc::new(ProxyStats::new(None, Arc::new(limiter.clone())));

        // One request without the field, two with different priorities: the
        // admission outcome must not differ by priority.
        let plain = r#"{"model":"m","messages":[]}"#;
        let low = r#"{"model":"m","messages":[],"priority":0}"#;
        let high = r#"{"model":"m","messages":[],"priority":9}"#;
        std::thread::scope(|scope| {
            for body in [plain, low, high] {
                let (mut client, server) = client_pair();
                let route_limiter = limiter.clone();
                let route_config = Arc::clone(&config);
                let route_stats = Arc::clone(&stats);
                let handle = scope.spawn(move || {
                    let mut server = server;
                    route(
                        &mut server,
                        &route_config,
                        &route_limiter,
                        None,
                        &route_stats,
                        None,
                        None,
                    )
                });
                let (status, _headers, response) = post_request(&mut client, body);
                assert_eq!(status, 200, "every request is admitted: {response}");
                handle
                    .join()
                    .expect("the route thread must not panic")
                    .expect("the route succeeds");
            }
        });

        let bodies = captured.lock().expect("the capture locks").clone();
        assert_eq!(bodies.len(), 3, "the stub saw every request");
        assert_eq!(bodies[0], plain.as_bytes(), "the plain body passes through");
        assert_eq!(
            bodies[1],
            low.as_bytes(),
            "priority 0 passes through unchanged"
        );
        assert_eq!(
            bodies[2],
            high.as_bytes(),
            "priority 9 passes through unchanged"
        );

        // Admission is identical with and without the field: the same
        // counters a plain request produces, three times over.
        let snap = stats.snapshot();
        assert_eq!(snap["common"]["requests_total"], json!(3));
        assert_eq!(snap["requests_served"], json!(3));
        assert_eq!(snap["limiter"]["admitted_total"], json!(3));
        assert_eq!(snap["limiter"]["shed_total"], json!(0));
        assert_eq!(snap["common"]["requests_rejected_total"], json!(0));
    }

    /// S8/S9: the 503 overload refusal keeps `Retry-After: 1` and the
    /// existing backpressure headers, and adds the exact rate-limit headers:
    /// the shed spends nothing, so r is the budget the held lease left and t
    /// is the reset edge of that lease's grant.
    #[test]
    fn the_503_overload_refusal_carries_the_rate_limit_headers() {
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(1)
                .slot_ttl(Duration::from_secs(600))
                .max_waiters(0)
                .max_requests_per_minute(3)
                .try_build()
                .expect("valid test configuration"),
        );
        // The held lease spends one of the 3 units; the second request is
        // shed at once (bounded queue full) before any upstream is touched.
        let holder = limiter.acquire().expect("the held lease");
        let config = test_config(start_stub_upstream());
        let stats = ProxyStats::new(None, Arc::new(limiter.clone()));
        let (mut client, server) = client_pair();
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(&mut server, &config, &limiter, None, &stats, None, None)
        });

        let (status, headers, body) = post_request(&mut client, r#"{"model":"m"}"#);
        assert_eq!(status, 503, "the shed refusal: {body}");
        assert_eq!(
            header_of(&headers, "retry-after"),
            Some("1"),
            "the shed keeps Retry-After: 1"
        );
        assert_eq!(
            header_of(&headers, "ratelimit-policy"),
            Some("\"omlx-rpm\";q=3;w=60")
        );
        assert_eq!(
            header_of(&headers, "ratelimit"),
            Some("\"omlx-rpm\";r=2;t=60"),
            "the shed spent nothing: r is the held lease's remainder"
        );
        assert!(header_of(&headers, "x-omlx-queue-wait-ms").is_some());
        assert_eq!(header_of(&headers, "x-omlx-limiter-in-use"), Some("1/1"));
        assert!(
            body.contains("rate limiter rejected the request"),
            "the refusal keeps the overload shape: {body}"
        );
        drop(holder);
        route_handle
            .join()
            .expect("the route thread must not panic")
            .expect_err("the shed refusal ends the route with an error");
    }

    /// S8/S9: with RPM off there is no policy to report — the headers are
    /// absent on a proxied response and on the proxy's own refusals, and the
    /// builder returns nothing.
    #[test]
    fn the_rate_limit_headers_are_absent_when_rpm_is_off() {
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(2)
                .slot_ttl(Duration::from_secs(600))
                .try_build()
                .expect("valid test configuration"),
        );
        assert!(
            rate_limit_headers(&limiter).is_empty(),
            "no RPM policy: no headers"
        );

        // A proxied response under a limiter without RPM: no rate-limit
        // headers, the backpressure headers stay.
        let stub_port = start_stub_upstream();
        let config = test_config(stub_port);
        let stats = ProxyStats::new(None, Arc::new(limiter.clone()));
        let (mut client, server) = client_pair();
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(&mut server, &config, &limiter, None, &stats, None, None)
        });
        let (status, headers, _body) = post_request(&mut client, r#"{"model":"m"}"#);
        assert_eq!(status, 200);
        assert_eq!(header_of(&headers, "ratelimit-policy"), None);
        assert_eq!(header_of(&headers, "ratelimit"), None);
        assert!(header_of(&headers, "x-omlx-queue-wait-ms").is_some());
        route_handle
            .join()
            .expect("the route thread must not panic")
            .expect("the route succeeds");
    }

    /// The proxy's own refusals (request hygiene) carry the
    /// headers too whenever the adapter has a RPM policy: a refusal is a
    /// refusal of the client, and the report describes the policy state.
    #[test]
    fn an_own_refusal_carries_the_rate_limit_headers_when_rpm_is_on() {
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(2)
                .slot_ttl(Duration::from_secs(600))
                .max_requests_per_minute(4)
                .try_build()
                .expect("valid test configuration"),
        );
        let config = test_config(start_stub_upstream());
        let stats = ProxyStats::new(None, Arc::new(limiter.clone()));
        let (mut client, server) = client_pair();
        let route_handle = std::thread::spawn(move || {
            let mut server = server;
            route(&mut server, &config, &limiter, None, &stats, None, None)
        });
        // An invalid request line (lowercase method): refused with 400 before
        // the body, the lease and the upstream.
        let _ = client.write_all(b"get /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        let _ = client.flush();
        let (status, headers, body) = read_response(&client);
        assert_eq!(status, 400, "the bad method is refused: {body}");
        assert_eq!(
            header_of(&headers, "ratelimit-policy"),
            Some("\"omlx-rpm\";q=4;w=60")
        );
        assert_eq!(
            header_of(&headers, "ratelimit"),
            Some("\"omlx-rpm\";r=4;t=0"),
            "the window holds no grant: t = 0"
        );
        assert!(route_handle
            .join()
            .expect("the route thread must not panic")
            .is_err());
    }

    /// The header builder reports the snapshot exactly: the policy names the
    /// limit and the window, the report carries the remaining budget and the
    /// reset edge in whole seconds (0 when the window holds no grant), and
    /// the window is always the configured one.
    #[test]
    fn rate_limit_headers_report_the_snapshot_exactly() {
        let limiter = adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(4)
                .slot_ttl(Duration::from_secs(600))
                .max_requests_per_minute(7)
                .try_build()
                .expect("valid test configuration"),
        );
        // Fresh window: full budget, no grant recorded, nothing frees yet.
        assert_eq!(
            rate_limit_headers(&limiter),
            vec![
                ("RateLimit-Policy", "\"omlx-rpm\";q=7;w=60".to_string()),
                ("RateLimit", "\"omlx-rpm\";r=7;t=0".to_string()),
            ]
        );
        // One cost-2 grant: 5 units left, the edge is the grant's slide.
        let _grant = limiter
            .try_acquire_cost(std::num::NonZeroU32::new(2).expect("2"))
            .expect("the grant fits");
        let headers = rate_limit_headers(&limiter);
        assert_eq!(
            headers
                .iter()
                .find(|(name, _)| *name == "RateLimit")
                .map(|(_, value)| value.as_str()),
            Some("\"omlx-rpm\";r=5;t=60")
        );
    }

    /// Integer seconds, rounded up: a partial second still costs a whole one.
    #[test]
    fn ceil_seconds_rounds_up_to_whole_seconds() {
        assert_eq!(ceil_seconds(Duration::ZERO), 0);
        assert_eq!(ceil_seconds(Duration::from_nanos(1)), 1);
        assert_eq!(ceil_seconds(Duration::from_millis(1500)), 2);
        assert_eq!(ceil_seconds(Duration::from_secs(2)), 2);
        assert_eq!(
            ceil_seconds(Duration::from_secs(59) + Duration::from_millis(1)),
            60
        );
    }

    // ── S4/T4: the adaptive overload controller ──────────────────────────
    //
    // Deterministic by construction: a fake sampler supplies the pressure
    // readings, a fake clock advances time only when a test says so, and
    // every assertion reads OBSERVABLE effects — the limiter's effective
    // limits through `Stats` and the /stats `adaptive` section — never
    // private controller state.

    /// A deterministic sampler: hands out the queued samples in order and
    /// repeats the last one; counts every call.
    #[derive(Default)]
    struct FakeSampler {
        samples: Mutex<Vec<PressureSample>>,
        calls: AtomicUsize,
    }

    impl FakeSampler {
        fn new(samples: Vec<PressureSample>) -> Self {
            Self {
                samples: Mutex::new(samples),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl PressureSampler for FakeSampler {
        fn sample(&self) -> PressureSample {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut samples = self.samples.lock().expect("the fake sampler lock");
            if samples.len() > 1 {
                samples.remove(0)
            } else {
                samples.first().cloned().unwrap_or_default()
            }
        }
    }

    /// A deterministic clock: time moves only when a test advances it.
    struct FakeClock {
        now_ms: AtomicU64,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                now_ms: AtomicU64::new(0),
            }
        }

        fn advance(&self, millis: u64) {
            self.now_ms.fetch_add(millis, Ordering::Relaxed);
        }
    }

    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.now_ms.load(Ordering::Relaxed)
        }
    }

    /// A calm reading: every host signal low.
    fn calm_sample() -> PressureSample {
        PressureSample {
            gpu_utilization_percent: Some(5.0),
            vram_used_percent: Some(10.0),
            memory_pressure_level: Some(0),
            memory_pressure: Some("normal".to_string()),
            swap_used_percent: Some(1.0),
            stale: false,
        }
    }

    /// A high-pressure reading: every host signal high, but not extreme.
    fn high_pressure_sample() -> PressureSample {
        PressureSample {
            gpu_utilization_percent: Some(95.0),
            vram_used_percent: Some(90.0),
            memory_pressure_level: Some(2),
            memory_pressure: Some("critical".to_string()),
            swap_used_percent: Some(50.0),
            stale: false,
        }
    }

    /// An extreme reading: every host signal at its maximum.
    fn extreme_sample() -> PressureSample {
        PressureSample {
            gpu_utilization_percent: Some(100.0),
            vram_used_percent: Some(100.0),
            memory_pressure_level: Some(2),
            memory_pressure: Some("critical".to_string()),
            swap_used_percent: Some(100.0),
            stale: false,
        }
    }

    /// A wired controller harness: a real limiter (the observable surface),
    /// a real `ProxyStats` carrying the /stats `adaptive` section, a fake
    /// sampler and a fake clock. The controller adapts the limiter's
    /// effective limits; the tests read them through `Stats` and the
    /// snapshot.
    struct ControllerHarness {
        limiter: Arc<RateLimiter>,
        stats: Arc<ProxyStats>,
        controller: Arc<AdaptiveController>,
        clock: Arc<FakeClock>,
        sampler: Arc<FakeSampler>,
    }

    fn controller_harness(
        max_concurrent: usize,
        rpm: Option<usize>,
        samples: Vec<PressureSample>,
    ) -> ControllerHarness {
        let mut builder = adapter::Config::builder()
            .max_concurrent(max_concurrent)
            .slot_ttl(Duration::from_secs(600));
        if let Some(rpm) = rpm {
            builder = builder.max_requests_per_minute(rpm);
        }
        let limiter = Arc::new(adapter::RateLimiter::new(
            builder.try_build().expect("valid test configuration"),
        ));
        let sampler = Arc::new(FakeSampler::new(samples));
        let clock = Arc::new(FakeClock::new());
        let adaptive = AdaptiveConfig {
            enabled: true,
            ..AdaptiveConfig::default()
        };
        let controller = Arc::new(AdaptiveController::new(
            &adaptive,
            sampler.clone(),
            clock.clone(),
            Arc::clone(&limiter),
        ));
        let stats = Arc::new(
            ProxyStats::new(None, Arc::clone(&limiter))
                .with_adaptive(Some(Arc::clone(&controller))),
        );
        ControllerHarness {
            limiter,
            stats,
            controller,
            clock,
            sampler,
        }
    }

    /// (a) The score math: every signal bounded [0,1], the score a weighted
    /// average over the signals present, nulls renormalized away, and an
    /// all-unknown input yielding no score — never zero.
    #[test]
    fn adaptive_pressure_score_averages_the_available_signals() {
        // Every signal present: gpu 0.8, vram 0.5, memory level 2 -> 1.0,
        // occupancy 4/8 -> 0.5, queue 0, throughput 0.
        let signals = pressure_signals(
            &PressureSample {
                gpu_utilization_percent: Some(80.0),
                vram_used_percent: Some(50.0),
                memory_pressure_level: Some(2),
                memory_pressure: None,
                swap_used_percent: None,
                stale: false,
            },
            4,
            8,
            Some(0),
            Some(0.0),
            5_000.0,
            1_000.0,
        );
        let expected = 0.25 * 0.8 + 0.2 * 0.5 + 0.2 * 1.0 + 0.2 * 0.5;
        let score = pressure_score(&signals, AdaptiveConfig::default().signal_weights)
            .expect("a score with signals present");
        assert!((score - expected).abs() < 1e-9, "score was {score}");

        // Nulls: only gpu (0.5), occupancy (2/8 -> 0.25) and the queue
        // (empty -> 0.0, a measurement, not unknown) are present; the score
        // renormalizes over their weights.
        let signals = pressure_signals(
            &PressureSample {
                gpu_utilization_percent: Some(50.0),
                vram_used_percent: None,
                memory_pressure_level: None,
                memory_pressure: None,
                swap_used_percent: None,
                stale: false,
            },
            2,
            8,
            None,
            None,
            5_000.0,
            1_000.0,
        );
        let expected = (0.25 * 0.5 + 0.2 * 0.25 + 0.1 * 0.0) / (0.25 + 0.2 + 0.1);
        let score = pressure_score(&signals, AdaptiveConfig::default().signal_weights)
            .expect("a score with signals present");
        assert!((score - expected).abs() < 1e-9, "score was {score}");

        // Every signal unknown: no score, never zero pressure.
        let signals = PressureSignals::default();
        assert!(pressure_score(&signals, AdaptiveConfig::default().signal_weights).is_none());

        // Out-of-range inputs clamp into [0,1] instead of poisoning the score.
        let signals = pressure_signals(
            &PressureSample {
                gpu_utilization_percent: Some(250.0),
                vram_used_percent: Some(-10.0),
                memory_pressure_level: Some(9),
                memory_pressure: None,
                swap_used_percent: None,
                stale: false,
            },
            99,
            8,
            Some(99_999),
            Some(99_999.0),
            5_000.0,
            1_000.0,
        );
        let score = pressure_score(&signals, AdaptiveConfig::default().signal_weights)
            .expect("a score with signals present");
        assert!((0.0..=1.0).contains(&score), "score was {score}");
    }

    /// (b) Decrease under pressure: a high EWMA multiplicative-decreases
    /// concurrency and rate, clamped to the configured floor band.
    #[test]
    fn adaptive_high_pressure_decreases_the_effective_limits() {
        let ControllerHarness {
            limiter,
            stats,
            controller,
            clock,
            sampler: _sampler,
        } = controller_harness(8, Some(60), vec![high_pressure_sample()]);
        // The first tick adapts from the first score: 8 * 0.75 = 6, 60 * 0.75 = 45.
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 6);
        assert_eq!(limiter.stats().rpm_limit, Some(45));
        // A second high tick keeps decreasing until the floor band (50% of 8 = 4).
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(
            limiter.stats().max_concurrent,
            4,
            "clamped to the floor band"
        );
        let snap = stats.snapshot();
        assert_eq!(snap["adaptive"]["effective_max_concurrent"], 4);
        assert_eq!(snap["adaptive"]["paused"], false);
    }

    /// (c) Slow increase under calm: a low EWMA additive-increases the
    /// limits by the configured step, clamped to the ceiling band.
    #[test]
    fn adaptive_calm_pressure_increases_the_effective_limits_slowly() {
        let ControllerHarness {
            limiter,
            stats,
            controller,
            clock,
            sampler: _sampler,
        } = controller_harness(8, Some(60), vec![calm_sample()]);
        // Start at the floor band: 50% of 8 = 4, and 50% of 60 = 30.
        limiter.set_max_concurrent(4).expect("the floor is valid");
        limiter
            .set_max_requests_per_minute(Some(30))
            .expect("the floor is valid");
        // The first tick reads the limiter's effective limits (the source of
        // truth) and adds one step: 4 -> 5, 30 -> 31.
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 5);
        assert_eq!(limiter.stats().rpm_limit, Some(31));
        // Twenty more calm ticks: concurrency caps at the ceiling band
        // (150% of 8 = 12); rate adds one step per tick (31 + 20 = 51).
        for _ in 0..20 {
            clock.advance(5_000);
            controller.tick(&stats);
        }
        assert_eq!(
            limiter.stats().max_concurrent,
            12,
            "capped at the ceiling band"
        );
        assert_eq!(limiter.stats().rpm_limit, Some(51));
    }

    /// (d) Extreme-pressure pause: N consecutive extreme samples floor the
    /// limits (concurrency 1, RPM the small pause floor) — the pause model,
    /// NOT the `set_enforced` kill switch — and calm resumes at the floor
    /// band.
    #[test]
    fn adaptive_extreme_pressure_pauses_admissions_at_the_floor() {
        let ControllerHarness {
            limiter,
            stats,
            controller,
            clock,
            sampler: _sampler,
        } = controller_harness(8, Some(60), vec![extreme_sample()]);
        // Hold every slot so the occupancy signal reads 8/8: the score is a
        // true 1.0, extreme on every tick.
        let mut leases = Vec::new();
        for _ in 0..8 {
            leases.push(limiter.acquire().expect("the capacity admits"));
        }
        // Ticks 1-2: extreme counts toward the pause, AIMD decreases meanwhile.
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 6);
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 4);
        // Tick 3: the extreme count reaches extreme_samples (3) -> pause.
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(
            limiter.stats().max_concurrent,
            1,
            "the pause floors concurrency"
        );
        assert_eq!(limiter.stats().rpm_limit, Some(1), "the pause floors RPM");
        let snap = stats.snapshot();
        assert_eq!(snap["adaptive"]["paused"], true);
        // Staying extreme keeps the pause.
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 1);
        // Calm resumes at the floor band (50% of 8 = 4, 50% of 60 = 30).
        let ControllerHarness {
            limiter: limiter2,
            stats: stats2,
            controller: controller2,
            clock: clock2,
            sampler: _sampler2,
        } = controller_harness(
            8,
            Some(60),
            vec![
                extreme_sample(),
                extreme_sample(),
                extreme_sample(),
                calm_sample(),
            ],
        );
        let mut leases2 = Vec::new();
        for _ in 0..8 {
            leases2.push(limiter2.acquire().expect("the capacity admits"));
        }
        controller2.tick(&stats2); // extreme 1
        clock2.advance(5_000);
        controller2.tick(&stats2); // extreme 2
        clock2.advance(5_000);
        controller2.tick(&stats2); // extreme 3 -> pause
        assert_eq!(limiter2.stats().max_concurrent, 1);
        // The leases drain and the sampler now repeats the calm sample.
        // The EWMA is sticky: one calm tick is not enough (0.7 * 0.85
        // still sits above the high threshold), two are — then the pause
        // lifts at the floor band (50% of 8 = 4, 50% of 60 = 30).
        drop(leases2);
        clock2.advance(5_000);
        controller2.tick(&stats2); // calm 1: the EWMA is still sticky
        assert_eq!(
            limiter2.stats().max_concurrent,
            1,
            "still paused after one calm tick"
        );
        clock2.advance(5_000);
        controller2.tick(&stats2); // calm 2: the pause lifts
        assert_eq!(
            limiter2.stats().max_concurrent,
            4,
            "resumed at the floor band"
        );
        assert_eq!(limiter2.stats().rpm_limit, Some(30));
        let snap = stats2.snapshot();
        assert_eq!(snap["adaptive"]["paused"], false);
        drop(leases);
    }

    /// (e) Disabled means no calls to the limiter setters and no sampling:
    /// the controller never touches the limiter, and /stats carries no
    /// `adaptive` section (byte-identical behavior when disabled).
    #[test]
    fn adaptive_disabled_controller_never_touches_the_limiter() {
        let limiter = Arc::new(limiter(8));
        let sampler = Arc::new(FakeSampler::new(vec![extreme_sample()]));
        let clock = Arc::new(FakeClock::new());
        let adaptive = AdaptiveConfig::default(); // enabled = false
        let controller = AdaptiveController::new(
            &adaptive,
            sampler.clone(),
            clock.clone(),
            Arc::clone(&limiter),
        );
        let stats = ProxyStats::new(None, Arc::clone(&limiter));
        controller.tick(&stats);
        clock.advance(60_000);
        controller.tick(&stats);
        assert_eq!(sampler.calls(), 0, "a disabled controller never samples");
        assert_eq!(limiter.stats().max_concurrent, 8, "no setter was called");
        assert_eq!(limiter.stats().rpm_limit, None);
        // S8: with the controller disabled, /stats carries no adaptive section.
        let snap = stats.snapshot();
        assert!(snap.get("adaptive").is_none());
    }

    /// The /stats `adaptive` section reports the controller additively:
    /// enabled, the smoothed score, the effective limits, the pause state
    /// and the tick count.
    #[test]
    fn the_stats_snapshot_carries_the_adaptive_section_when_enabled() {
        let ControllerHarness {
            limiter,
            stats,
            controller,
            ..
        } = controller_harness(8, Some(60), vec![calm_sample()]);
        let snap = stats.snapshot();
        let adaptive = &snap["adaptive"];
        assert_eq!(adaptive["enabled"], true);
        assert!(adaptive["pressure_score"].is_null(), "no sample yet");
        assert_eq!(adaptive["effective_max_concurrent"], 8);
        assert_eq!(adaptive["effective_max_requests_per_minute"], 60);
        assert_eq!(adaptive["paused"], false);
        assert_eq!(adaptive["ticks"], 0);
        controller.tick(&stats);
        let snap = stats.snapshot();
        let score = snap["adaptive"]["pressure_score"]
            .as_f64()
            .expect("a score after a tick");
        assert!((0.0..=1.0).contains(&score), "score was {score}");
        assert_eq!(snap["adaptive"]["ticks"], 1);
        // S3 (audit #3): the limiter section reports the LIVE effective
        // limit — the same value the adaptive section reports once the
        // controller adapted it (the additive increase moved 8 -> 9 here).
        assert_eq!(snap["limiter"]["max_concurrent"], 9);
        assert_eq!(
            snap["limiter"]["max_concurrent"],
            snap["adaptive"]["effective_max_concurrent"]
        );
        let _ = limiter;
    }

    /// (f) Unknown signals never fabricate pressure: an all-unknown sample
    /// is no evidence — the score stays null, the EWMA does not move, and
    /// the limits never change (neither high nor low).
    #[test]
    fn adaptive_unknown_signals_never_fabricate_pressure() {
        let ControllerHarness {
            limiter,
            stats,
            controller,
            clock,
            sampler: _sampler,
        } = controller_harness(8, Some(60), vec![PressureSample::default()]);
        controller.tick(&stats);
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 8, "unknown is not calm");
        assert_eq!(
            limiter.stats().rpm_limit,
            Some(60),
            "unknown is not pressure"
        );
        let snap = stats.snapshot();
        assert!(snap["adaptive"]["pressure_score"].is_null());
        assert_eq!(
            snap["adaptive"]["ticks"], 0,
            "an unknown tick is not a control tick"
        );
    }

    /// The control loop is gated by the interval: within the interval no
    /// second sample is taken; at the interval the loop runs again.
    #[test]
    fn adaptive_control_loop_is_gated_by_the_interval() {
        let ControllerHarness {
            stats,
            controller,
            clock,
            sampler,
            ..
        } = controller_harness(8, Some(60), vec![calm_sample()]);
        controller.tick(&stats);
        assert_eq!(sampler.calls(), 1);
        // Within the interval: no second sample.
        clock.advance(4_999);
        controller.tick(&stats);
        assert_eq!(sampler.calls(), 1);
        // Exactly at the interval: the loop runs again.
        clock.advance(1);
        controller.tick(&stats);
        assert_eq!(sampler.calls(), 2);
    }

    /// The default sampler parses the OS_monitor `osmonitor/system-stats`
    /// schema (T1): keys present with values, keys present with null
    /// (unknown, never 0), and the memory-pressure word as the fallback
    /// when the level is null.
    #[test]
    fn adaptive_os_monitor_sampler_parses_the_system_stats_schema() {
        let json = r#"{"schema":"osmonitor/system-stats","schema_version":1,"source":"system","window":"instant","captured_at":"2026-01-01T00:00:00Z","gpu":{"utilization_percent":42.5,"memory_used_bytes":1024,"memory_total_bytes":2048,"memory_used_percent":50.0},"memory":{"pressure_level":1,"pressure":"warn"},"swap":{"used_bytes":10,"total_bytes":100},"unavailable_reason":null}"#;
        let sample = parse_system_stats_json(json).expect("the schema parses");
        assert_eq!(sample.gpu_utilization_percent, Some(42.5));
        assert_eq!(sample.vram_used_percent, Some(50.0));
        assert_eq!(sample.memory_pressure_level, Some(1));
        assert_eq!(sample.memory_pressure.as_deref(), Some("warn"));
        assert_eq!(sample.swap_used_percent, Some(10.0));
        assert!(!sample.stale);
        assert!(!sample.is_unknown());

        // Nulls stay unknown — never zero.
        let json = r#"{"schema":"osmonitor/system-stats","schema_version":1,"gpu":{"utilization_percent":null,"memory_used_percent":null},"memory":{"pressure_level":null,"pressure":null},"swap":{"used_bytes":0,"total_bytes":0}}"#;
        let sample = parse_system_stats_json(json).expect("the schema parses");
        assert!(sample.gpu_utilization_percent.is_none());
        assert!(sample.vram_used_percent.is_none());
        assert!(sample.memory_pressure_level.is_none());
        assert!(sample.memory_pressure.is_none());
        assert!(sample.is_unknown(), "all-null is unknown, never zero");

        // The pressure word carries the signal when the level is null.
        let json = r#"{"schema":"osmonitor/system-stats","schema_version":1,"memory":{"pressure_level":null,"pressure":"critical"}}"#;
        let sample = parse_system_stats_json(json).expect("the schema parses");
        let signals = pressure_signals(&sample, 0, 8, None, None, 5_000.0, 1_000.0);
        assert_eq!(
            signals.memory,
            Some(1.0),
            "critical maps to the top of [0,1]"
        );

        // A foreign schema or junk is not a reading.
        assert!(parse_system_stats_json(r#"{"schema":"something-else"}"#).is_none());
        assert!(parse_system_stats_json("not json").is_none());
    }

    /// (audit L2, "unknown never zero") The memory-pressure word carries the
    /// signal only when it names a known level. A foreign word is unknown —
    /// the memory signal stays `None` and its weight renormalizes away —
    /// never a fabricated `0.0` that would read as low pressure. The known
    /// words keep their documented values.
    #[test]
    fn adaptive_unknown_pressure_word_is_unknown_never_zero() {
        let sample_with = |word: Option<&str>| PressureSample {
            memory_pressure: word.map(str::to_string),
            ..PressureSample::default()
        };

        // The known words keep their documented values.
        let signals = pressure_signals(
            &sample_with(Some("critical")),
            0,
            0,
            None,
            None,
            5_000.0,
            1_000.0,
        );
        assert_eq!(
            signals.memory,
            Some(1.0),
            "critical maps to the top of [0,1]"
        );
        let signals = pressure_signals(
            &sample_with(Some("warn")),
            0,
            0,
            None,
            None,
            5_000.0,
            1_000.0,
        );
        assert_eq!(
            signals.memory,
            Some(0.5),
            "warn maps to the middle of [0,1]"
        );

        // An unknown word is unknown: None, never a fabricated 0.0.
        let signals = pressure_signals(
            &sample_with(Some("purple")),
            0,
            0,
            None,
            None,
            5_000.0,
            1_000.0,
        );
        assert_eq!(
            signals.memory, None,
            "an unknown pressure word is unknown, never zero pressure"
        );

        // An unknown word renormalizes away exactly like an absent one: the
        // score does not move (with max_concurrent 0 the occupancy is
        // unknown too; the queue's 0.0 is a measurement, not unknown).
        let weights = AdaptiveConfig::default().signal_weights;
        let unknown = pressure_signals(
            &sample_with(Some("purple")),
            0,
            0,
            None,
            None,
            5_000.0,
            1_000.0,
        );
        let absent = pressure_signals(&sample_with(None), 0, 0, None, None, 5_000.0, 1_000.0);
        assert_eq!(
            pressure_score(&unknown, weights),
            pressure_score(&absent, weights),
            "an unknown word must not move the score"
        );
    }

    /// The default sampler is best-effort: a missing binary yields an
    /// unknown sample (never a panic, never zero pressure), and a failed
    /// call after a good one serves the cached last good reading, marked
    /// stale.
    #[test]
    fn adaptive_os_monitor_sampler_is_best_effort_and_caches_the_last_good_reading() {
        // A missing binary: unknown, never zero pressure.
        let sampler = OSMonitorSampler::new(Some("/nonexistent/OSMonitorApp".to_string()));
        let sample = sampler.sample();
        assert!(sample.is_unknown(), "a failed sample is unknown");
        assert!(!sample.stale);

        // A script that answers once with the schema, then fails: the second
        // call serves the cached reading, marked stale.
        let dir = std::env::temp_dir().join(format!(
            "omlx-sampler-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("the scratch dir creates");
        let script = dir.join("fake-osmonitor.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             count_file=\"$0.count\"\n\
             n=$(cat \"$count_file\" 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo $n > \"$count_file\"\n\
             if [ $n -gt 1 ]; then exit 1; fi\n\
             echo '{\"schema\":\"osmonitor/system-stats\",\"schema_version\":1,\"gpu\":{\"utilization_percent\":42.0,\"memory_used_percent\":50.0},\"memory\":{\"pressure_level\":1,\"pressure\":\"warn\"},\"swap\":{\"used_bytes\":0,\"total_bytes\":0}}'\n",
        )
        .expect("the script writes");
        // The sampler spawns it: it must be executable.
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script)
                .expect("the script metadata")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).expect("the script is executable");
        }

        let sampler = OSMonitorSampler::new(Some(script.display().to_string()));
        let first = sampler.sample();
        assert_eq!(first.gpu_utilization_percent, Some(42.0));
        assert!(!first.stale);
        let second = sampler.sample();
        assert_eq!(
            second.gpu_utilization_percent,
            Some(42.0),
            "the cached last good reading serves the failure"
        );
        assert!(second.stale, "a cached reading is marked stale");

        // Teardown: the scratch directory goes away with the test.
        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(dir.join("fake-osmonitor.sh.count"));
        let _ = std::fs::remove_dir(&dir);
    }

    /// S12 (F12), ODD resilience-efficiency-2 T8: the sampler never holds
    /// the last-good cache lock across its run — a slow sampler cannot block
    /// a concurrent sample. The old shape locked the cache for the whole
    /// bounded wait, so a second concurrent call queued behind the first
    /// run (≈ 2× the timeout); with the run unlocked, both calls overlap
    /// (≈ 1× the timeout each).
    #[test]
    fn adaptive_os_monitor_sampler_does_not_hold_the_cache_lock_across_a_slow_run() {
        // A script that outlives the sampler timeout: every run burns the
        // whole bounded wait and yields nothing (killed at the deadline).
        // `exec` keeps the child the sleep itself, so the kill reaps it and
        // no orphan outlives the test.
        let dir = std::env::temp_dir().join(format!(
            "omlx-sampler-lock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("the scratch dir creates");
        let marker = dir.join("started");
        let script = dir.join("slow-osmonitor.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch '{}'\nexec sleep 30\n", marker.display()),
        )
        .expect("the script writes");
        // The sampler spawns it: it must be executable.
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script)
                .expect("the script metadata")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).expect("the script is executable");
        }

        let sampler = Arc::new(
            OSMonitorSampler::new(Some(script.display().to_string()))
                .with_timeout(Duration::from_secs(2)),
        );

        // Thread A starts the slow sample: once the marker appears it is
        // inside `run()`, and the old shape holds the cache lock for the
        // whole bounded wait from here.
        let slow = Arc::clone(&sampler);
        let a = std::thread::spawn(move || slow.sample());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(Instant::now() < deadline, "the slow sampler never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Thread B samples concurrently: with the lock held across the run
        // it would wait for A's whole bounded wait plus its own (≈ 2× the
        // timeout); unlocked, it runs its own call immediately (≈ 1×).
        let start = Instant::now();
        let sample = sampler.sample();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "a concurrent sample waited for the slow run's cache lock ({:?})",
            elapsed
        );
        // Both runs yielded nothing and the cache stayed empty: unknown,
        // never zero pressure, never a fabricated stale reading.
        assert!(sample.is_unknown());
        assert!(!sample.stale);
        assert!(a.join().expect("the slow sample returns").is_unknown());

        // Teardown: the scratch directory goes away with the test.
        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_dir(&dir);
    }

    // ── ODD gateway-control-dashboard T2 (S7/S9/S10): the admin control
    // surface — additive, loopback-guarded POST endpoints on the existing
    // proxy. Every assertion reads the OBSERVABLE state: the limiter's
    // effective limits through `Stats`, the /stats snapshot, and the
    // endpoint responses themselves.

    /// The shapes the admin test helpers hand back: one admin response
    /// (status, headers, body), the same plus the route's own result, and
    /// the same plus the route's join handle — the unblock test needs the
    /// unjoined variant because it must release its held lease before
    /// joining (the route frame blocks on that lease until it does).
    type AdminReply = (u16, Vec<(String, String)>, String);
    type AdminRouteResult = (u16, Vec<(String, String)>, String, Result<(), String>);
    type AdminRouteHandle = (
        u16,
        Vec<(String, String)>,
        String,
        std::thread::JoinHandle<Result<(), String>>,
    );

    /// POST one admin request (path + optional JSON body) on the
    /// proxy-side stream and read the whole response. A bounded read
    /// timeout keeps a request that never gets an answer (a proxy path that
    /// blocks, e.g. before the admin surface exists) from hanging the test.
    fn admin_request(client: &mut TcpStream, path: &str, body: Option<&str>) -> AdminReply {
        let _ = client.set_read_timeout(Some(Duration::from_secs(10)));
        let body = body.unwrap_or("");
        let _ = client.write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        );
        let _ = client.flush();
        read_response(client)
    }

    /// Run one `route` frame against a connected client pair and issue one
    /// admin request, returning the response plus the route's own result.
    /// The limiter, the stats and the optional controller are the
    /// observable surface the assertions read.
    fn admin_route_call(
        config: Config,
        limiter: Arc<RateLimiter>,
        stats: Arc<ProxyStats>,
        adaptive: Option<Arc<AdaptiveController>>,
        path: &str,
        body: Option<&str>,
    ) -> AdminRouteResult {
        let (mut client, server) = client_pair();
        let route_limiter = Arc::clone(&limiter);
        let route_stats = Arc::clone(&stats);
        let handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &route_stats,
                None,
                adaptive.as_deref(),
            )
        });
        let (status, headers, text) = admin_request(&mut client, path, body);
        let route_result = handle.join().expect("the route thread must not panic");
        (status, headers, text, route_result)
    }

    /// Like `admin_route_call`, but returns the route thread's join handle
    /// without joining: the caller decides when the route frame may finish
    /// (the unblock test must release its held lease first, or the route —
    /// blocked on that lease before the admin surface exists — never ends).
    fn admin_route_call_unjoined(
        config: Config,
        limiter: Arc<RateLimiter>,
        stats: Arc<ProxyStats>,
        adaptive: Option<Arc<AdaptiveController>>,
        path: &str,
        body: Option<&str>,
    ) -> AdminRouteHandle {
        let (mut client, server) = client_pair();
        let route_limiter = Arc::clone(&limiter);
        let route_stats = Arc::clone(&stats);
        let handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &route_stats,
                None,
                adaptive.as_deref(),
            )
        });
        let (status, headers, text) = admin_request(&mut client, path, body);
        (status, headers, text, handle)
    }

    /// (a) `POST /admin/limits` changes the effective limiter state and the
    /// response reports it; the read endpoints keep their own shape (S9).
    #[test]
    fn admin_limits_sets_the_effective_limits_and_reports_them() {
        let limiter = Arc::new(limiter(2));
        let config = test_config(start_stub_upstream());
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        let (status, _headers, body, route_result) = admin_route_call(
            config,
            Arc::clone(&limiter),
            Arc::clone(&stats),
            None,
            "/admin/limits",
            Some(r#"{"max_concurrent":4,"max_requests_per_minute":10}"#),
        );
        assert_eq!(status, 200, "the limits call is answered: {body}");
        route_result.expect("the route succeeds");
        // The effective state moved — the limiter is the source of truth.
        assert_eq!(limiter.stats().max_concurrent, 4);
        assert_eq!(limiter.stats().rpm_limit, Some(10));
        // The response reports the resulting effective state.
        let response: serde_json::Value = serde_json::from_str(&body).expect("a JSON response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["limiter"]["max_concurrent"], 4);
        assert_eq!(response["limiter"]["rpm_limit"], 10);
        assert_eq!(response["limiter"]["in_use"], 0);
        // S3 (audit #3): /stats reports the LIVE effective limits — the
        // same source as the admin response — not the configured ones.
        let snap = stats.snapshot();
        assert_eq!(snap["limiter"]["max_concurrent"], 4);
        assert_eq!(snap["limiter"]["rpm_limit"], 10);
        assert!(snap.get("adaptive").is_none());
    }

    /// (e) Invalid values are rejected without changing state: zero
    /// concurrency, `Some(0)` RPM, a valid concurrency paired with an
    /// invalid RPM (the whole call rolls back), an empty object and junk.
    #[test]
    fn admin_limits_rejects_invalid_values_without_changing_state() {
        let limiter = Arc::new(adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(2)
                .slot_ttl(Duration::from_secs(600))
                .max_requests_per_minute(30)
                .try_build()
                .expect("valid test configuration"),
        ));
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        let call = |body: Option<&str>| {
            admin_route_call(
                test_config(start_stub_upstream()),
                Arc::clone(&limiter),
                Arc::clone(&stats),
                None,
                "/admin/limits",
                body,
            )
        };
        // Zero concurrency: refused, nothing changes.
        let (status, _headers, body, route_result) = call(Some(r#"{"max_concurrent":0}"#));
        assert_eq!(status, 400, "zero concurrency is refused: {body}");
        assert!(route_result.is_err());
        assert_eq!(limiter.stats().max_concurrent, 2);
        assert_eq!(limiter.stats().rpm_limit, Some(30));
        // Some(0) RPM: refused, nothing changes.
        let (status, _headers, body, _) = call(Some(r#"{"max_requests_per_minute":0}"#));
        assert_eq!(status, 400, "Some(0) RPM is refused: {body}");
        assert_eq!(limiter.stats().rpm_limit, Some(30));
        // A valid concurrency paired with an invalid RPM: the whole call is
        // refused and the concurrency change rolls back.
        let (status, _headers, body, _) =
            call(Some(r#"{"max_concurrent":8,"max_requests_per_minute":0}"#));
        assert_eq!(status, 400, "the paired call is refused: {body}");
        assert_eq!(
            limiter.stats().max_concurrent,
            2,
            "the rejected call left nothing behind"
        );
        // Neither key, and junk: refused.
        assert_eq!(call(Some("{}")).0, 400);
        assert_eq!(call(Some("not json")).0, 400);
        assert_eq!(limiter.stats().max_concurrent, 2);
        assert_eq!(limiter.stats().rpm_limit, Some(30));
    }

    /// (b) `POST /admin/limits/reset` restores the startup defaults from
    /// `config.limits` — including clearing an adaptive override.
    #[test]
    fn admin_limits_reset_restores_the_configured_defaults() {
        let limiter = Arc::new(adapter::RateLimiter::new(
            adapter::Config::builder()
                .max_concurrent(6)
                .slot_ttl(Duration::from_secs(600))
                .max_requests_per_minute(30)
                .try_build()
                .expect("valid test configuration"),
        ));
        let mut config = test_config(start_stub_upstream());
        config.limits.max_concurrent = 6;
        config.limits.max_requests_per_minute = Some(30);
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        // An adaptive override drifted the effective limits away.
        limiter.set_max_concurrent(1).expect("valid");
        limiter.set_max_requests_per_minute(Some(2)).expect("valid");
        let (status, _headers, body, route_result) = admin_route_call(
            config,
            Arc::clone(&limiter),
            Arc::clone(&stats),
            None,
            "/admin/limits/reset",
            None,
        );
        assert_eq!(status, 200, "the reset is answered: {body}");
        route_result.expect("the route succeeds");
        assert_eq!(limiter.stats().max_concurrent, 6, "the configured default");
        assert_eq!(
            limiter.stats().rpm_limit,
            Some(30),
            "the configured default"
        );
        let response: serde_json::Value = serde_json::from_str(&body).expect("a JSON response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["limiter"]["max_concurrent"], 6);
        assert_eq!(response["limiter"]["rpm_limit"], 30);
    }

    /// (c) `POST /admin/admission/unblock` raises the concurrency via the
    /// setter, which wakes the parked waiters — the "desatascar la cola"
    /// operation. It is NOT a queue flush: there is no queue, backpressure
    /// is blocking admission.
    #[test]
    fn admin_admission_unblock_wakes_a_parked_waiter() {
        let limiter = Arc::new(limiter(1));
        let config = test_config(start_stub_upstream());
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        let holder = limiter.acquire().expect("the first lease");
        let (tx, rx) = std::sync::mpsc::channel();
        let parked = Arc::clone(&limiter);
        let waiter = std::thread::spawn(move || {
            let _lease = parked.acquire().expect("admitted after the unblock");
            tx.send(()).expect("the wake signal reaches the test");
        });
        // Give the waiter a moment to park.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(limiter.stats().waiting, 1, "the waiter is parked");
        let (status, _headers, body, route_handle) = admin_route_call_unjoined(
            config,
            Arc::clone(&limiter),
            Arc::clone(&stats),
            None,
            "/admin/admission/unblock",
            Some(r#"{"max_concurrent":2}"#),
        );
        // Release the held lease whatever the outcome, so the route frame
        // (blocked on this lease before the admin surface exists) and the
        // parked waiter always finish — the test never hangs on a missing
        // endpoint, it fails.
        drop(holder);
        let route_result = route_handle
            .join()
            .expect("the route thread must not panic");
        assert_eq!(status, 200, "the unblock is answered: {body}");
        route_result.expect("the route succeeds");
        // The parked waiter woke: the setter signalled it.
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the parked waiter wakes");
        assert_eq!(limiter.stats().max_concurrent, 2);
        // The response reports in_use/max and the admission counters.
        let response: serde_json::Value = serde_json::from_str(&body).expect("a JSON response");
        assert_eq!(response["limiter"]["max_concurrent"], 2);
        assert!(response["limiter"]["in_use"].is_number());
        assert!(response["limiter"]["admitted_total"].is_number());
        assert!(response["limiter"]["shed_total"].is_number());
        assert!(response["limiter"]["timed_out_total"].is_number());
        waiter.join().expect("the waiter thread must not panic");
    }

    /// (c) With no caller-supplied value, unblock raises to the configured
    /// ceiling: the adaptive band ceiling when the controller is enabled,
    /// the configured `max_concurrent` otherwise.
    #[test]
    fn admin_admission_unblock_defaults_to_the_configured_ceiling() {
        // Without adaptive: the configured limit.
        let limiter = Arc::new(limiter(4));
        let mut config = test_config(start_stub_upstream());
        config.limits.max_concurrent = 4;
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        limiter.set_max_concurrent(1).expect("valid");
        let (status, _headers, body, route_result) = admin_route_call(
            config,
            Arc::clone(&limiter),
            Arc::clone(&stats),
            None,
            "/admin/admission/unblock",
            None,
        );
        assert_eq!(status, 200, "the unblock is answered: {body}");
        route_result.expect("the route succeeds");
        assert_eq!(limiter.stats().max_concurrent, 4, "the configured ceiling");
        let response: serde_json::Value = serde_json::from_str(&body).expect("a JSON response");
        assert_eq!(response["limiter"]["max_concurrent"], 4);

        // With adaptive: the band ceiling (150% of the configured 8 = 12).
        let ControllerHarness {
            limiter: limiter2,
            stats: stats2,
            controller: controller2,
            ..
        } = controller_harness(8, None, vec![calm_sample()]);
        limiter2.set_max_concurrent(1).expect("valid");
        let (status, _headers, _body, route_result) = admin_route_call(
            test_config(start_stub_upstream()),
            Arc::clone(&limiter2),
            Arc::clone(&stats2),
            Some(Arc::clone(&controller2)),
            "/admin/admission/unblock",
            None,
        );
        assert_eq!(status, 200);
        route_result.expect("the route succeeds");
        assert_eq!(
            limiter2.stats().max_concurrent,
            12,
            "the adaptive band ceiling"
        );
    }

    /// (d) `POST /admin/adaptive/pause` forces the controller's floor
    /// (concurrency 1, pause_rpm) WITHOUT calling `set_enforced` — the kill
    /// switch stays on — and `/admin/adaptive/resume` clears the pause so
    /// the next tick recomputes. A reset clears the adaptive override too.
    #[test]
    fn admin_adaptive_pause_floors_without_the_kill_switch_and_resume_recomputes() {
        let ControllerHarness {
            limiter,
            stats,
            controller,
            clock,
            sampler: _sampler,
        } = controller_harness(8, Some(60), vec![calm_sample()]);
        let call = |path: &str| {
            // The configured defaults the reset endpoint restores: the same
            // values the harness limiter was built from.
            let mut config = test_config(start_stub_upstream());
            config.limits.max_concurrent = 8;
            config.limits.max_requests_per_minute = Some(60);
            admin_route_call(
                config,
                Arc::clone(&limiter),
                Arc::clone(&stats),
                Some(Arc::clone(&controller)),
                path,
                None,
            )
        };
        // Pause: the floor band, the kill switch untouched.
        let (status, _headers, body, route_result) = call("/admin/adaptive/pause");
        assert_eq!(status, 200, "the pause is answered: {body}");
        route_result.expect("the route succeeds");
        assert_eq!(
            limiter.stats().max_concurrent,
            1,
            "the pause floors concurrency"
        );
        assert_eq!(limiter.stats().rpm_limit, Some(1), "the pause floors RPM");
        assert!(limiter.is_enforced(), "pause NEVER flips the kill switch");
        let response: serde_json::Value = serde_json::from_str(&body).expect("a JSON response");
        assert_eq!(
            response["adaptive"]["paused"], true,
            "the response reports the adaptive state"
        );
        assert_eq!(stats.snapshot()["adaptive"]["paused"], true);
        // A manual pause holds: the control loop does not lift it on its own.
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(limiter.stats().max_concurrent, 1, "the manual pause holds");
        // Resume: the flag clears; the limits stay until the next tick.
        let (status, _headers, body, route_result) = call("/admin/adaptive/resume");
        assert_eq!(status, 200, "the resume is answered: {body}");
        route_result.expect("the route succeeds");
        assert_eq!(stats.snapshot()["adaptive"]["paused"], false);
        assert!(limiter.is_enforced());
        assert_eq!(
            limiter.stats().max_concurrent,
            1,
            "resume does not touch the limits"
        );
        // The next tick recomputes from the live evidence (calm: +1 step,
        // clamped up to the floor band — 50% of the configured 8).
        clock.advance(5_000);
        controller.tick(&stats);
        assert_eq!(
            limiter.stats().max_concurrent,
            4,
            "the loop recomputes to the floor band after resume"
        );
        // A reset restores the configured defaults and clears the override.
        let (status, _headers, _body, route_result) = call("/admin/limits/reset");
        assert_eq!(status, 200);
        route_result.expect("the route succeeds");
        assert_eq!(limiter.stats().max_concurrent, 8);
        assert_eq!(limiter.stats().rpm_limit, Some(60));
        assert_eq!(stats.snapshot()["adaptive"]["paused"], false);
    }

    /// The adaptive endpoints only mean something with the controller
    /// enabled: without one they refuse (409) and touch nothing.
    #[test]
    fn admin_adaptive_endpoints_refuse_when_the_controller_is_disabled() {
        let limiter = Arc::new(limiter(8));
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        for path in ["/admin/adaptive/pause", "/admin/adaptive/resume"] {
            let (status, _headers, body, route_result) = admin_route_call(
                test_config(start_stub_upstream()),
                Arc::clone(&limiter),
                Arc::clone(&stats),
                None,
                path,
                None,
            );
            assert_eq!(status, 409, "{path} refuses without a controller: {body}");
            assert!(
                body.contains("adaptive"),
                "the refusal names the condition: {body}"
            );
            assert!(route_result.is_err());
        }
        assert_eq!(limiter.stats().max_concurrent, 8);
        assert!(limiter.is_enforced());
    }

    /// The admin surface answers locally and never proxies: a non-POST
    /// method is 405, an unknown admin path is 404 — neither reaches the
    /// upstream, and neither changes state.
    #[test]
    fn admin_surface_guards_method_and_path() {
        let limiter = Arc::new(limiter(2));
        let config = test_config(start_stub_upstream());
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        // GET on an admin path: 405, nothing changes.
        let (mut client, server) = client_pair();
        let route_limiter = Arc::clone(&limiter);
        let route_stats = Arc::clone(&stats);
        let handle = std::thread::spawn(move || {
            let mut server = server;
            route(
                &mut server,
                &config,
                &route_limiter,
                None,
                &route_stats,
                None,
                None,
            )
        });
        let _ = client.write_all(b"GET /admin/limits HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        let _ = client.flush();
        let (status, _headers, body) = read_response(&client);
        assert_eq!(status, 405, "GET on an admin path is refused: {body}");
        assert!(handle
            .join()
            .expect("the route thread must not panic")
            .is_err());
        assert_eq!(limiter.stats().max_concurrent, 2);
        // Unknown admin path: 404.
        let (status, _headers, body, route_result) = admin_route_call(
            test_config(start_stub_upstream()),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            None,
            "/admin/nope",
            None,
        );
        assert_eq!(status, 404, "an unknown admin path is refused: {body}");
        assert!(route_result.is_err());
    }

    /// The S10 loopback guard predicate: 127.0.0.0/8 and ::1 pass; every
    /// other peer is refused. The listener binds 127.0.0.1 today; this is
    /// the explicit backstop.
    #[test]
    fn the_admin_loopback_guard_accepts_only_loopback_peers() {
        let loopback = |octets: [u8; 4]| SocketAddr::from((octets, 4321));
        assert!(peer_is_loopback(&loopback([127, 0, 0, 1])));
        assert!(peer_is_loopback(&loopback([127, 8, 3, 9])));
        assert!(!peer_is_loopback(&loopback([192, 168, 1, 7])));
        assert!(!peer_is_loopback(&loopback([10, 0, 0, 7])));
        assert!(!peer_is_loopback(&loopback([0, 0, 0, 0])));
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 4321));
        assert!(peer_is_loopback(&v6));
    }

    /// Admin calls are control-plane, not serving-surface: they never count
    /// toward `requests_total`/`requests_served`, never take a lease and
    /// never touch the upstream — the same deal /healthz and /stats keep.
    #[test]
    fn admin_calls_never_touch_the_serving_surface_counters() {
        let limiter = Arc::new(limiter(2));
        let config = test_config(start_stub_upstream());
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        let (status, _headers, _body, route_result) = admin_route_call(
            config,
            Arc::clone(&limiter),
            Arc::clone(&stats),
            None,
            "/admin/limits",
            Some(r#"{"max_concurrent":3}"#),
        );
        assert_eq!(status, 200);
        route_result.expect("the route succeeds");
        let snap = stats.snapshot();
        assert_eq!(snap["common"]["requests_total"], 0);
        assert_eq!(snap["requests_served"], 0);
        assert_eq!(snap["errors"], 0);
        assert_eq!(limiter.stats().admitted_total, 0, "no lease was taken");
    }

    // ── The loop guard (T2, S3/S4/S6) ────────────────────────────────────

    /// A `LoopGuardConfig` with the repeat-signature detector selected at
    /// the given thresholds — the shape the behavior tests below drive.
    fn repeat_guard(threshold: usize, stop_after: Option<usize>) -> crate::config::LoopGuardConfig {
        crate::config::LoopGuardConfig {
            enabled: true,
            provider: "omlx".to_string(),
            inject_prompt: crate::config::DEFAULT_LOOP_GUARD_INJECT_PROMPT.to_string(),
            detectors: crate::config::LoopGuardDetectors {
                repeat_signature: Some(crate::config::RepeatSignatureConfig {
                    threshold,
                    stop_after,
                }),
                ..Default::default()
            },
        }
    }

    /// A config pointed at the stub upstream with the given loop-guard
    /// config applied over the default limits.
    fn loop_guard_test_config(stub_port: u16, guard: crate::config::LoopGuardConfig) -> Config {
        let mut config = test_config(stub_port);
        config.limits.loop_guard = guard;
        config
    }

    /// The loop-guard state for the behavior tests: the policy built from
    /// the given guard config.
    fn loop_guard_state(guard: &crate::config::LoopGuardConfig) -> Arc<LoopGuardState> {
        Arc::new(LoopGuardState::new(
            guard.try_policy().expect("the test guard is valid"),
        ))
    }

    /// A stub upstream that counts the requests it actually receives, so a
    /// test can prove a refusal never reached the upstream.
    fn start_counting_stub_upstream() -> (u16, Arc<AtomicUsize>) {
        let received = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&received);
        let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
        let port = listener.local_addr().expect("the stub port").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let counter = Arc::clone(&counter);
                std::thread::spawn(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    let mut reader = BufReader::new(stream.try_clone().expect("the stub clones"));
                    let mut line = String::new();
                    let mut content_length = 0usize;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            if name.trim().eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    let _ = reader.read_exact(&mut body);
                    let payload = b"{\"ok\":true}";
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        )
                        .as_bytes(),
                    );
                    let _ = stream.write_all(payload);
                    let _ = stream.flush();
                });
            }
        });
        (port, received)
    }

    /// POST one body with an optional tool-signature header to the proxy-side
    /// stream and read the whole response.
    fn post_request_with_signature(
        client: &mut TcpStream,
        body: &str,
        signature: Option<&str>,
    ) -> (u16, Vec<(String, String)>, String) {
        let signature_header = signature
            .map(|sig| format!("X-Omlx-Tool-Signature: {sig}\r\n"))
            .unwrap_or_default();
        let _ = client.write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\n{signature_header}Content-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        );
        let _ = client.flush();
        read_response(client)
    }

    /// Run one route frame against a client pair and POST one request,
    /// returning the response plus the route's own result (a stop refusal
    /// ends the route with `Err`).
    fn route_post(
        config: Config,
        limiter: Arc<adapter::RateLimiter>,
        stats: Arc<ProxyStats>,
        body: &str,
        signature: Option<&str>,
    ) -> AdminRouteResult {
        let (mut client, server) = client_pair();
        let handle = std::thread::spawn(move || {
            let mut server = server;
            route(&mut server, &config, &limiter, None, &stats, None, None)
        });
        let (status, headers, text) = post_request_with_signature(&mut client, body, signature);
        let route_result = handle.join().expect("the route thread must not panic");
        (status, headers, text, route_result)
    }

    /// T2 (S4/S6): disabled is the default and stays byte-identical — the
    /// proxied answer carries no loop-guard header and /stats carries no
    /// `loop_guard` section, with every legacy field intact.
    #[test]
    fn the_disabled_loop_guard_is_byte_identical() {
        let stub_port = start_stub_upstream();
        let config = test_config(stub_port); // default limits: loop_guard disabled
        let limiter = Arc::new(limiter(2));
        let stats = Arc::new(ProxyStats::new(None, Arc::clone(&limiter)));
        let (status, headers, body, route_result) = route_post(
            config,
            limiter,
            Arc::clone(&stats),
            r#"{"model":"m","messages":[]}"#,
            None,
        );
        assert_eq!(status, 200, "the stub answers through the proxy: {body}");
        route_result.expect("the route succeeds");
        assert!(
            header_of(&headers, "x-omlx-loop-guard").is_none(),
            "a disabled guard never adds the header"
        );
        assert!(body.contains("{\"ok\":true}"), "the body passes through");
        let snap = stats.snapshot();
        assert!(
            snap.get("loop_guard").is_none(),
            "a disabled guard adds no /stats section"
        );
        // The legacy fields keep their own values.
        assert_eq!(snap["requests_served"], 1);
        assert_eq!(snap["common"]["requests_total"], 1);
        assert!(snap["limiter"]["in_use"].is_number());
    }

    /// T2 (S3): enabled with a repeat-signature history produces the
    /// additive `X-Omlx-Loop-Guard: inject` header on the proxied answer —
    /// the body is never rewritten, the client adapter decides how to
    /// inject, and /stats reports the verdict additively.
    #[test]
    fn the_enabled_loop_guard_injects_on_a_repeated_signature() {
        let stub_port = start_stub_upstream();
        let guard_config = repeat_guard(3, None);
        let config = loop_guard_test_config(stub_port, guard_config.clone());
        let limiter = Arc::new(limiter(2));
        let guard = loop_guard_state(&guard_config);
        let stats = Arc::new(
            ProxyStats::new(None, Arc::clone(&limiter)).with_loop_guard(Some(Arc::clone(&guard))),
        );
        let body = r#"{"model":"m","messages":[]}"#;
        // Calls one and two observe: no header yet.
        for _ in 0..2 {
            let (status, headers, body_text, result) = route_post(
                config.clone(),
                Arc::clone(&limiter),
                Arc::clone(&stats),
                body,
                Some("grep -rn https://"),
            );
            assert_eq!(
                status, 200,
                "the stub answers through the proxy: {body_text}"
            );
            result.expect("the route succeeds");
            assert_eq!(
                header_of(&headers, "x-omlx-loop-guard"),
                None,
                "the first two identical calls only observe"
            );
            assert!(
                body_text.contains("{\"ok\":true}"),
                "the body is never rewritten"
            );
        }
        // The third identical call injects: the additive header rides the
        // proxied answer, the body passes through untouched.
        let (status, headers, body_text, result) = route_post(
            config,
            limiter,
            stats.clone(),
            body,
            Some("grep -rn https://"),
        );
        assert_eq!(
            status, 200,
            "the stub answers through the proxy: {body_text}"
        );
        result.expect("the route succeeds");
        assert_eq!(
            header_of(&headers, "x-omlx-loop-guard"),
            Some("inject"),
            "three identical signatures fire the inject action"
        );
        assert!(
            body_text.contains("{\"ok\":true}"),
            "the body is never rewritten"
        );
        // /stats reports the verdict additively.
        let snap = stats.snapshot();
        let section = &snap["loop_guard"];
        assert_eq!(section["enabled"], true);
        assert_eq!(section["provider"], "omlx");
        assert_eq!(section["last_action"], "inject");
        assert!(section["last_reason"].is_null());
        assert_eq!(section["evaluations"], 3);
        // The legacy fields keep their own values.
        assert_eq!(snap["requests_served"], 3);
        assert_eq!(snap["common"]["requests_total"], 3);
    }

    /// T2 (S4): the stop action refuses with 409 and the reason, never
    /// forwarding upstream — the counting stub proves the refusal never
    /// reached it.
    #[test]
    fn the_enabled_loop_guard_stops_without_contacting_the_upstream() {
        let (stub_port, received) = start_counting_stub_upstream();
        let guard_config = repeat_guard(2, Some(3));
        let config = loop_guard_test_config(stub_port, guard_config.clone());
        let limiter = Arc::new(limiter(2));
        let guard = loop_guard_state(&guard_config);
        let stats = Arc::new(
            ProxyStats::new(None, Arc::clone(&limiter)).with_loop_guard(Some(Arc::clone(&guard))),
        );
        let body = r#"{"model":"m","messages":[]}"#;
        // Call one observes (200, upstream reached).
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            Some("same-tool"),
        );
        assert_eq!(
            status, 200,
            "the stub answers through the proxy: {body_text}"
        );
        result.expect("the route succeeds");
        assert!(header_of(&headers, "x-omlx-loop-guard").is_none());
        // Call two injects (200 + header, upstream reached).
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            Some("same-tool"),
        );
        assert_eq!(
            status, 200,
            "the stub answers through the proxy: {body_text}"
        );
        result.expect("the route succeeds");
        assert_eq!(header_of(&headers, "x-omlx-loop-guard"), Some("inject"));
        // Call three stops: 409 with the reason, no upstream forwarding.
        let (status, headers, body_text, result) =
            route_post(config, limiter, stats.clone(), body, Some("same-tool"));
        assert_eq!(
            status, 409,
            "the stop action refuses the admission: {body_text}"
        );
        assert_eq!(header_of(&headers, "x-omlx-loop-guard"), Some("stop"));
        let response: serde_json::Value = serde_json::from_str(&body_text).expect("a JSON refusal");
        let reason = response["error"]["message"].as_str().expect("the reason");
        assert!(reason.contains("identical tool signatures"), "{reason}");
        assert!(reason.contains("stop threshold 3"), "{reason}");
        assert!(result.is_err(), "the route reports the refusal");
        // The refusal never reached the upstream: only the first two calls did.
        assert_eq!(
            received.load(Ordering::Relaxed),
            2,
            "the stop refused before the upstream"
        );
        // /stats reports the stop additively.
        let snap = stats.snapshot();
        let section = &snap["loop_guard"];
        assert_eq!(section["last_action"], "stop");
        assert_eq!(section["last_reason"], reason);
        assert_eq!(section["evaluations"], 3);
    }

    /// T2 (S6): the /stats `loop_guard` section is additive — present only
    /// when the guard is opted in, and every legacy field keeps its own
    /// value either way.
    #[test]
    fn the_stats_loop_guard_section_is_additive() {
        // Disabled: no section, legacy fields intact.
        let stats = proxy_stats(16, None);
        let snap = stats.snapshot();
        assert!(snap.get("loop_guard").is_none());
        assert_eq!(snap["requests_served"], 0);
        assert!(snap["common"]["requests_total"].is_number());

        // Enabled: the section appears with the guard's state.
        let guard_config = repeat_guard(3, None);
        let guard = loop_guard_state(&guard_config);
        let stats = ProxyStats::new(None, Arc::new(limiter(2))).with_loop_guard(Some(guard));
        let snap = stats.snapshot();
        let section = &snap["loop_guard"];
        assert_eq!(section["enabled"], true);
        assert_eq!(section["provider"], "omlx");
        assert_eq!(section["last_action"], "observe");
        assert!(section["last_reason"].is_null());
        assert_eq!(section["evaluations"], 0);
        // The legacy fields keep their own values.
        assert_eq!(snap["requests_served"], 0);
        assert_eq!(snap["errors"], 0);
        assert!(snap["limiter"]["max_concurrent"].is_number());
        assert!(snap["tokens"]["reserved"].is_number());
    }

    /// T2: the signal the proxy builds from a request — the explicit
    /// signature header hashes deterministically, the method+path fallback
    /// differs from it, and the proxy-observed counters advance per request.
    #[test]
    fn the_loop_guard_signal_carries_the_request_evidence() {
        let guard_config = repeat_guard(3, None);
        let guard = loop_guard_state(&guard_config);
        let head = http::RequestHead {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![(
                "X-Omlx-Tool-Signature".to_string(),
                "grep -rn x".to_string(),
            )],
        };
        let signal = loop_guard_signal(&guard, &head, "/v1/chat/completions", Some(b"body"));
        assert!(signal.tool_signature_hash.is_some());
        assert_eq!(signal.turn_index, 1);
        assert_eq!(signal.tool_count, 1);
        assert!(signal.tokens_in.is_some());
        assert!(signal.tokens_out.is_none());
        // The same signature hashes the same; the counters advance.
        let again = loop_guard_signal(&guard, &head, "/v1/chat/completions", Some(b"body"));
        assert_eq!(signal.tool_signature_hash, again.tool_signature_hash);
        assert_eq!(again.turn_index, 2);
        assert_eq!(again.tool_count, 2);
        // Without the header the method+path fallback still signs the request.
        let bare = http::RequestHead {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: Vec::new(),
        };
        let fallback = loop_guard_signal(&guard, &bare, "/v1/chat/completions", None);
        assert!(fallback.tool_signature_hash.is_some());
        assert_ne!(signal.tool_signature_hash, fallback.tool_signature_hash);
        assert_eq!(fallback.turn_index, 3);
        assert_eq!(
            fallback.tool_count, 2,
            "the fallback is not a declared tool call"
        );
    }

    /// S9 (F3): the proxy applies the finite waiter bound at startup — the
    /// config layer's `None` means "unconfigured", never "unbounded" in
    /// effect: a flood or a disconnect can never park unbounded threads,
    /// and a configured bound (including the deliberate zero, "never
    /// park") passes through untouched.
    #[test]
    fn the_proxy_bounds_the_waiter_queue_by_default() {
        let config = test_config(1);
        let built = effective_adapter_config(&config).expect("the default limits build");
        assert_eq!(
            built.max_waiters,
            Some(config::DEFAULT_MAX_WAITERS),
            "the unset waiter bound gets the finite default"
        );
        // The default bound is a constant, so its finiteness is a
        // compile-time pin, not a test-time one
        // (clippy::assertions_on_constants).
        const _: () = {
            assert!(
                config::DEFAULT_MAX_WAITERS > 0,
                "the default bound is finite"
            );
        };

        let mut configured = test_config(1);
        configured.limits.max_waiters = Some(0);
        assert_eq!(
            effective_adapter_config(&configured)
                .expect("valid")
                .max_waiters,
            Some(0),
            "the deliberate never-park setting passes through"
        );

        let mut configured = test_config(1);
        configured.limits.max_waiters = Some(5);
        assert_eq!(
            effective_adapter_config(&configured)
                .expect("valid")
                .max_waiters,
            Some(5),
            "a configured bound passes through"
        );
    }

    /// S9 (F3): the token wait is bounded. A blocked reserve gives up at
    /// the deadline and is admitted unreserved — the budget fails open
    /// under sustained pressure, exactly like the never-fit case — instead
    /// of parking the thread forever; a timed-out reserve takes nothing.
    #[test]
    fn the_token_wait_deadline_bounds_a_blocked_reservation() {
        let budget = TokenBudget::new(1000).with_wait_deadline(Duration::from_millis(120));
        let held = budget
            .reserve(800)
            .expect("a free budget admits immediately");
        let started = Instant::now();
        let timed_out = budget.reserve(400);
        assert!(
            timed_out.is_none(),
            "the deadline admits the request unreserved"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(120),
            "it waited out the deadline before giving up"
        );
        assert_eq!(budget.reserved(), 800, "the timed-out reserve took nothing");
        drop(held);
        // The freed budget admits again right after the drop.
        let next = budget.reserve(400).expect("admitted after the drop");
        drop(next);
    }

    /// S10 (F10): the aggregate in-flight body budget. A take the remaining
    /// budget cannot cover is refused — never queued — and leaves the
    /// budget untouched; a dropped guard frees its bytes for the next
    /// request. No sleeps involved.
    #[test]
    fn the_inflight_body_budget_bounds_aggregate_bytes_and_frees_on_drop() {
        let budget = BodyBudget::new(300);
        let first = budget.try_take(200).expect("the first take fits");
        assert!(
            budget.try_take(200).is_none(),
            "400 bytes exceed the 300-byte budget"
        );
        assert_eq!(
            budget.live(),
            200,
            "a refused take leaves the budget untouched"
        );
        drop(first);
        assert_eq!(budget.live(), 0, "the dropped guard frees its bytes");
        let second = budget
            .try_take(200)
            .expect("the dropped guard frees the bytes");
        assert!(budget.try_take(101).is_none(), "101 exceeds what is left");
        assert_eq!(budget.live(), 200);
        drop(second);
        // A body beyond the whole budget can never fit: always refused.
        let whole = BodyBudget::new(100);
        assert!(whole.try_take(101).is_none());
        assert_eq!(whole.live(), 0);
    }
}
