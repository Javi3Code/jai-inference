use super::adaptive::*;
use super::admin::*;
use super::admission::*;
use super::forward::*;
use super::loop_guard::*;
use super::request_log::*;
use super::server::*;
use super::streaming::*;
use super::telemetry::*;
use crate::config::DEFAULT_COMPLETION_RESERVE;
use crate::config::{self, AdaptiveConfig, Config};
use crate::http;
use jai_inference_rate_limiter_adapter as adapter;
use jai_inference_rate_limiter_adapter::RateLimiter;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    let row_first: serde_json::Value = serde_json::from_str(&first).expect("one valid JSON line");
    let row_second: serde_json::Value = serde_json::from_str(&second).expect("one valid JSON line");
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
    let tricky =
        b"{\"usage\": {\"note\": \"} { \\\"\", \"prompt_tokens\": 3, \"completion_tokens\": 4}}";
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

/// Gap 2 (authoritative usage): a streaming provider emits usage per chunk —
/// the last parseable block is authoritative (nan's `authoritativeUsage`
/// reads the region of the last usage object, `telemetry.go`), never a
/// superseded early one. A later block that cannot parse does not mask the
/// last parseable one, and a single block is a no-op for the rule.
#[test]
fn the_usage_extractor_keeps_the_last_parseable_block() {
    // The streamed answer repeats its usage: the final block is the one the
    // record states.
    let repeated = b"data: {\"usage\": {\"prompt_tokens\": 10, \"completion_tokens\": 2}}\n\n\
d: {\"usage\": {\"prompt_tokens\": 20, \"completion_tokens\": 5}}\n\n\
data: [DONE]\n\n";
    assert_eq!(
        usage_from_tail(repeated),
        Some(Usage {
            prompt_tokens: 20,
            completion_tokens: 5,
            reasoning_tokens: 0,
            cached_tokens: 0,
        })
    );
    // A later block that carries no counts does not mask the last parseable
    // one: the extraction stays honest — the best evidence in the tail wins,
    // never a fabricated count.
    let mixed = b"{\"usage\": {\"prompt_tokens\": 10, \"completion_tokens\": 2}}\n\
{\"usage\": {\"note\": \"no counts here\"}}";
    assert_eq!(
        usage_from_tail(mixed),
        Some(Usage {
            prompt_tokens: 10,
            completion_tokens: 2,
            reasoning_tokens: 0,
            cached_tokens: 0,
        })
    );
    // One block: unchanged — the last-wins rule is a no-op for a single
    // block, the shape the pre-fix behaviour pinned.
    let single = b"data: {\"usage\": {\"prompt_tokens\": 14, \"completion_tokens\": 8}}\n\
data: [DONE]\n\n";
    assert_eq!(
        usage_from_tail(single),
        Some(Usage {
            prompt_tokens: 14,
            completion_tokens: 8,
            reasoning_tokens: 0,
            cached_tokens: 0,
        })
    );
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
    let value: serde_json::Value = serde_json::from_slice(br#"{"model":42}"#).expect("valid JSON");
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
        let parsed = body.and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok());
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
    let bare: serde_json::Value =
        serde_json::from_str(&request_log_row(None, 502, 0, None)).expect("one valid JSON line");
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
    let bare: serde_json::Value =
        serde_json::from_str(&request_log_row(None, 502, 0, None)).expect("one valid JSON line");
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
    let four = limiter(4);
    let stats = ProxyStats::new(None, Arc::new(four.clone()));
    stats.in_use.fetch_add(2, Ordering::Relaxed);
    let headers = backpressure_headers(12, &stats, &four, None);
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(header("X-Omlx-Queue-Wait-Ms"), Some("12"));
    assert_eq!(header("X-Omlx-Limiter-In-Use"), Some("2/4"));
    // A request that did not queue measures 0; the header is always present.
    let idle = limiter(16);
    assert_eq!(
        backpressure_headers(
            0,
            &ProxyStats::new(None, Arc::new(idle.clone())),
            &idle,
            None
        )[0],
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
    let headers = backpressure_headers(0, &stats, &limiter, None);
    let in_use = headers
        .iter()
        .find(|(key, _)| *key == "X-Omlx-Limiter-In-Use")
        .map(|(_, value)| value.as_str());
    assert_eq!(in_use, Some("2/8"), "live max, the same pair as /stats");
}

/// ODD omlx-per-model-limits T2 (R2-001): the backpressure header carries
/// the resolved pool's OWN live pair — its `in_use` counter and its live
/// `max_concurrent` — the same pair `/stats` `models.<model>` reports, never
/// the default pool's global `in_use`: the header can never contradict
/// `/stats` nor exceed the resolved pool's cap.
#[test]
fn the_in_use_header_reports_the_resolved_pool() {
    let default = limiter(4);
    let mut config = test_config(start_stub_upstream());
    config.limits.models.insert(
        "rrf-dedicated".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(1),
            ..Default::default()
        },
    );
    let pools = Arc::new(ModelPools::build(&config).expect("the configured models build"));
    let stats =
        ProxyStats::new(None, Arc::new(default.clone())).with_model_pools(Arc::clone(&pools));
    // The default pool's global counter is busy — a decoy a model-pool
    // request must never report.
    stats.in_use.fetch_add(3, Ordering::Relaxed);
    let pool = pools.pool_for("rrf-dedicated").expect("configured");
    // The model pool carries one live holder of its own.
    pool.in_use.fetch_add(1, Ordering::Relaxed);
    let headers = backpressure_headers(0, &stats, &pool.limiter, Some(pool));
    let in_use = headers
        .iter()
        .find(|(key, _)| *key == "X-Omlx-Limiter-In-Use")
        .map(|(_, value)| value.as_str());
    assert_eq!(
        in_use,
        Some("1/1"),
        "the model pool's own live pair, never the default's global counter"
    );
    // The same live pair /stats reports for the pool.
    let snap = stats.snapshot();
    assert_eq!(
        format!(
            "{}/{}",
            snap["models"]["rrf-dedicated"]["in_use"],
            snap["models"]["rrf-dedicated"]["max_concurrent"]
        ),
        in_use.unwrap(),
        "the header is the same live pair /stats reports"
    );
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
    let body = br#"{"model":"m","messages":[{"role":"user","content":"aaaa"}],"max_tokens":64}"#;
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
    let body = format!(r#"{{"model":"m","messages":["{filler}"],"max_tokens":64}}"#).into_bytes();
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
    let body = br#"{"model":"m","messages":[{"role":"user","content":"aaaa"}],"max_tokens":64}"#;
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
    let head = http::parse_request_head("POST /v1/a\u{1}Evil HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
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

/// A stub upstream that answers with a response head and one SSE event,
/// then holds the connection open (no EOF, no further bytes) until a bounded
/// read expires — the shape a client disconnect interrupts: the proxy's
/// forwarding thread waits for a second event that never comes. Framing is
/// close-delimited (no length, no chunking): the body ends at EOF, which
/// only arrives when the hold expires or the proxy closes.
fn start_holding_stub() -> u16 {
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
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                      Connection: close\r\n\r\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"Hola\"}}]}\n\n",
                );
                let _ = stream.flush();
                // Hold: no EOF, no second event. The bounded read keeps the
                // stub thread from lingering once the proxy closes.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let mut byte = [0u8; 1];
                let _ = stream.read(&mut byte);
            });
        }
    });
    port
}

/// A stub upstream that answers its first attempt with a retryable
/// `503 + Retry-After: 2` and signals the test when the attempt reached it —
/// the shape the retry re-acquire failure needs: the stated 2 s Retry-After
/// is the window in which the test's holder can take the only slot.
fn start_retry_refusal_stub() -> (u16, std::sync::mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
    let port = listener.local_addr().expect("the stub port").port();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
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
                let _ = tx.send(());
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 2\r\n\
                      Content-Length: 16\r\nConnection: close\r\n\r\n{\"error\":\"busy\"}",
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
fn route_once(stub_port: u16, log_path: &Path, body: &str) -> (u16, Vec<(String, String)>, String) {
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

/// Reads the request log's rows: every JSON line of the file. The caller
/// reads only after the route thread has finished, so every row the route
/// recorded has landed (RequestLog flushes per append) — no polling.
fn read_log_rows(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .expect("the request log file exists")
        .lines()
        .map(|line| serde_json::from_str(line).expect("one valid JSON row"))
        .collect()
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

/// Gap 1 (dead upstream): the upstream never answers — the connection is
/// refused on a port nothing listens on — and the proxy answers its own 502.
/// nan logs dead-upstream attempts the same way; without the row omlx's log
/// understated failure rates. The row lands: status 502, `usage_seen` false,
/// the model the body named (never invented), the token keys absent.
#[test]
fn the_dead_upstream_502_reaches_the_request_log() {
    // A port bound a moment ago and released: nothing listens, the
    // connection is refused at once. Retry is off by default, so the single
    // attempt goes straight to the classified 502.
    let dead_port = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the probe binds");
        let port = listener.local_addr().expect("the probe port").port();
        drop(listener);
        port
    };
    let config = test_config(dead_port);
    let limiter = limiter(2);
    let stats = Arc::new(proxy_stats(2, None));
    let dir = ScratchDir::new("dead-upstream-row");
    let log_path = dir.path("requests.jsonl");
    let log = RequestLog::open(&log_path).expect("the log opens");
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
    let (status, _headers, body) = post_request(&mut client, r#"{"model":"fake-small"}"#);
    assert_eq!(
        status, 502,
        "the proxy's own 502 for the dead upstream: {body}"
    );
    handle
        .join()
        .expect("the route thread must not panic")
        .expect_err("the 502 ends the route with an error");

    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1, "exactly one row: the dead-upstream attempt");
    let row = &rows[0];
    assert_eq!(row["status"], 502);
    assert_eq!(row["model"], "fake-small", "the body named the model");
    assert_eq!(row["usage_seen"], false, "the upstream never answered");
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(
            row.get(key).is_none(),
            "{key} stays absent — never zero-invented"
        );
    }
    assert!(row["ts"].as_str().unwrap().ends_with('Z'));
    assert!(row["wait_time_ms"].as_u64().is_some());
}

/// Gap 1 (refusal): the admission refusal — a full concurrency bound with no
/// waiters — answers 503 before any upstream is touched. nan logs such a
/// refusal ("a refusal is a failure with no tokens", `recordRefusal`), and
/// omlx's row must land too: status 503, `usage_seen` false, the model the
/// admission path read from the body, the token keys absent.
#[test]
fn the_admission_refusal_503_reaches_the_request_log() {
    let limiter = adapter::RateLimiter::new(
        adapter::Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_secs(600))
            .max_waiters(0)
            .try_build()
            .expect("valid test configuration"),
    );
    // The held lease spends the only slot: the request is shed at once,
    // before any upstream is touched.
    let holder = limiter.acquire().expect("the held lease");
    let config = test_config(start_stub_upstream());
    let stats = ProxyStats::new(None, Arc::new(limiter.clone()));
    let dir = ScratchDir::new("refusal-row");
    let log_path = dir.path("requests.jsonl");
    let log = RequestLog::open(&log_path).expect("the log opens");
    let (mut client, server) = client_pair();
    let route_handle = std::thread::spawn(move || {
        let mut server = server;
        route(
            &mut server,
            &config,
            &limiter,
            Some(&log),
            &stats,
            None,
            None,
        )
    });
    let (status, _headers, body) = post_request(&mut client, r#"{"model":"fake-small"}"#);
    assert_eq!(status, 503, "the shed refusal: {body}");
    drop(holder);
    route_handle
        .join()
        .expect("the route thread must not panic")
        .expect_err("the refusal ends the route with an error");

    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1, "exactly one row: the refused request");
    let row = &rows[0];
    assert_eq!(row["status"], 503);
    assert_eq!(
        row["model"], "fake-small",
        "the admission path read the model from the body"
    );
    assert_eq!(
        row["usage_seen"], false,
        "a refusal never reached the upstream"
    );
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(
            row.get(key).is_none(),
            "{key} stays absent — never zero-invented"
        );
    }
    assert!(row["ts"].as_str().unwrap().ends_with('Z'));
    assert!(row["wait_time_ms"].as_u64().is_some());
}

/// Gap 2 (authoritative usage): a streaming provider emits usage per chunk —
/// the last block is authoritative (nan's `authoritativeUsage`), never a
/// superseded early one. The row carries the last block's counts through
/// the real request path.
#[test]
fn the_last_usage_block_is_the_one_the_log_row_records() {
    let payload: &'static [u8] = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Connection: close\r\n",
        "\r\n",
        "data: {\"choices\": [], \"usage\": {\"prompt_tokens\": 10, \"completion_tokens\": 2}}\n\n",
        "data: {\"choices\": [], \"usage\": {\"prompt_tokens\": 20, \"completion_tokens\": 5}}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes();
    let stub_port = start_stub_upstream_with_payload(payload);
    let dir = ScratchDir::new("last-usage-row");
    let log_path = dir.path("requests.jsonl");
    let (status, _headers, _body) = route_once(stub_port, &log_path, r#"{"model":"fake-small"}"#);
    assert_eq!(status, 200);
    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["status"], 200);
    assert_eq!(row["model"], "fake-small");
    assert_eq!(row["usage_seen"], true);
    assert_eq!(
        row["prompt_tokens"], 20,
        "the last usage block is authoritative, never the superseded first"
    );
    assert_eq!(row["completion_tokens"], 5);
}

/// Sibling pin: a clean forwarded 200 row is unchanged by the new log rows —
/// every key keeps its name and meaning: status, model, wait_time_ms, the
/// usage breakdowns, `usage_seen` true, ts.
#[test]
fn a_clean_forwarded_row_keeps_its_shape_and_counts() {
    let payload: &'static [u8] = concat!(
        "{\"choices\": [], \"usage\": {\"prompt_tokens\": 1240, \"completion_tokens\": 312, ",
        "\"prompt_tokens_details\": {\"cached_tokens\": 512}, ",
        "\"completion_tokens_details\": {\"reasoning_tokens\": 96}}}"
    )
    .as_bytes();
    let stub_port = start_stub_upstream_with_payload(payload);
    let dir = ScratchDir::new("clean-row");
    let log_path = dir.path("requests.jsonl");
    let (status, _headers, _body) = route_once(stub_port, &log_path, r#"{"model":"fake-small"}"#);
    assert_eq!(status, 200);
    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["status"], 200);
    assert_eq!(row["model"], "fake-small");
    assert_eq!(row["usage_seen"], true);
    assert_eq!(row["prompt_tokens"], 1240);
    assert_eq!(row["completion_tokens"], 312);
    assert_eq!(row["cached_tokens"], 512);
    assert_eq!(row["reasoning_tokens"], 96);
    assert!(row["ts"].as_str().unwrap().ends_with('Z'));
    assert!(row["wait_time_ms"].as_u64().is_some());
}

/// Sibling pin: a stream with a single usage block (the usage event rides
/// the final chunk, before [DONE]) logs the same counts as before — the
/// last-wins rule is a no-op for one block.
#[test]
fn a_single_usage_block_stream_logs_the_same_counts_as_before() {
    let payload: &'static [u8] = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream\r\n",
        "Connection: close\r\n",
        "\r\n",
        "data: {\"choices\": [{\"delta\": {\"content\": \"Hi\"}}]}\n\n",
        "data: {\"choices\": [], \"usage\": {\"prompt_tokens\": 14, \"completion_tokens\": 8, \"prompt_tokens_details\": {\"cached_tokens\": 12}}}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes();
    let stub_port = start_stub_upstream_with_payload(payload);
    let dir = ScratchDir::new("single-block-row");
    let log_path = dir.path("requests.jsonl");
    let (status, _headers, _body) = route_once(stub_port, &log_path, r#"{"model":"fake-small"}"#);
    assert_eq!(status, 200);
    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["usage_seen"], true);
    assert_eq!(row["prompt_tokens"], 14);
    assert_eq!(row["completion_tokens"], 8);
    assert_eq!(row["cached_tokens"], 12);
    assert!(row.get("reasoning_tokens").is_none());
}

/// Sibling pin (S11/F8): the interrupted stream still reaches the log —
/// exactly one row, the status the wire already carried, an honest
/// `usage_seen` false with the token keys absent. The client reads the head
/// and the first event (proof the stream is flowing), then leaves; the
/// proxy's forwarding thread waits for a second event the stub never sends,
/// notices the FIN, and settles the interrupted request. The route thread
/// records the row before it ends, so the join is the barrier — no polling.
#[test]
fn the_interrupted_stream_row_is_still_logged_once() {
    let stub_port = start_holding_stub();
    let dir = ScratchDir::new("interrupted-row");
    let log_path = dir.path("requests.jsonl");
    let config = test_config(stub_port);
    let limiter = limiter(2);
    let stats = Arc::new(proxy_stats(2, None));
    let log = RequestLog::open(&log_path).expect("the log opens");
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

    let body = r#"{"model":"fake-small"}"#;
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
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the head read is bounded");
    let mut reader = BufReader::new(client.try_clone().expect("the client clones"));
    // Read the response head...
    let mut line = String::new();
    let mut head_status = 0u16;
    let mut first = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => panic!("the proxy closed before the response head"),
            Ok(_) => {}
            Err(err) => panic!("reading the response head: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        if first {
            head_status = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0);
            first = false;
        }
    }
    assert_eq!(head_status, 200, "the stream head passes through");
    // ...then the first event: proof the proxy is forwarding, and the stub
    // now holds the second event.
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => panic!("the proxy closed before the first event"),
            Ok(_) => {}
            Err(err) => panic!("reading the first event: {err}"),
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.starts_with("data:") {
            assert!(
                trimmed.contains("Hola"),
                "the first event arrived: {trimmed}"
            );
            break;
        }
    }
    // The client is gone mid-stream: both copies close, so the proxy sees
    // the FIN while it waits for the stub's second event.
    drop(reader);
    drop(client);

    // The proxy notices the FIN and settles the interrupted request — the
    // route ends with an error after recording the row, so the join is the
    // barrier.
    handle
        .join()
        .expect("the route thread must not panic")
        .expect_err("the interrupted stream ends the route with an error");

    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1, "exactly one row: the interrupted request");
    let row = &rows[0];
    assert_eq!(
        row["status"], 200,
        "the row carries the status the wire already carried"
    );
    assert_eq!(row["model"], "fake-small");
    assert_eq!(
        row["usage_seen"], false,
        "no usage block rode the interrupted stream"
    );
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(
            row.get(key).is_none(),
            "{key} stays absent — never zero-invented"
        );
    }
    assert!(row["ts"].as_str().unwrap().ends_with('Z'));
    assert!(row["wait_time_ms"].as_u64().is_some());
}

/// The third proxy-answered-502-without-row site (the contract's intent: one
/// row per proxy-answered request): the retry re-acquire failure under the
/// gates — attempt 1 answered a retryable 503, the lease was released for
/// the stated 2 s Retry-After wait, and the re-acquire found the gate full.
/// The proxy answers its own 502; the row must land: status 502,
/// `usage_seen` false, the model the pre-loop parse named, the token keys
/// absent, wait_time_ms from the branch.
#[test]
fn the_retry_reacquire_failure_502_reaches_the_request_log() {
    let (stub_port, attempts) = start_retry_refusal_stub();
    let mut config = test_config(stub_port);
    // Retry on: the valid Idempotency-Key below gates the retry path.
    config.serve.retry.enabled = true;
    let limiter = adapter::RateLimiter::new(
        adapter::Config::builder()
            .max_concurrent(1)
            .slot_ttl(Duration::from_secs(600))
            .max_waiters(0)
            .try_build()
            .expect("valid test configuration"),
    );
    let stats = Arc::new(ProxyStats::new(None, Arc::new(limiter.clone())));
    let dir = ScratchDir::new("reacquire-row");
    let log_path = dir.path("requests.jsonl");
    let log = RequestLog::open(&log_path).expect("the log opens");
    let (mut client, server) = client_pair();
    let route_limiter = Arc::new(limiter.clone());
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

    // The retrying request: a valid Idempotency-Key opens the retry path.
    let body = r#"{"model":"fake-small"}"#;
    let _ = client.write_all(
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\n\
             Content-Type: application/json\r\nIdempotency-Key: test-key-1\r\n\
             Content-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .as_bytes(),
    );
    let _ = client.flush();
    client
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("the response read is bounded");

    // The stub saw attempt 1; the proxy releases the lease for the stated
    // 2 s Retry-After wait. The holder takes the only slot inside that wait
    // — the bounded retry loop lands right after the release, a full second
    // before the re-acquire.
    attempts
        .recv_timeout(Duration::from_secs(10))
        .expect("the first attempt reached the stub");
    let holder_deadline = Instant::now() + Duration::from_millis(1900);
    let holder = loop {
        if let Ok(slot) = limiter.acquire() {
            break slot;
        }
        assert!(
            Instant::now() < holder_deadline,
            "the holder never took the slot inside the retry wait"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    let (status, _headers, resp) = read_response(&client);
    assert_eq!(
        status, 502,
        "the re-acquire failure is answered with the classified error: {resp}"
    );
    assert!(
        resp.contains("re-acquired"),
        "the error names the re-acquire failure: {resp}"
    );
    drop(holder);
    handle
        .join()
        .expect("the route thread must not panic")
        .expect_err("the re-acquire failure ends the route with an error");

    let rows = read_log_rows(&log_path);
    assert_eq!(rows.len(), 1, "exactly one row: the re-acquire failure");
    let row = &rows[0];
    assert_eq!(row["status"], 502);
    assert_eq!(
        row["model"], "fake-small",
        "the pre-loop parse named the model"
    );
    assert_eq!(
        row["usage_seen"], false,
        "no upstream attempt followed the gate failure"
    );
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cached_tokens",
        "reasoning_tokens",
    ] {
        assert!(
            row.get(key).is_none(),
            "{key} stays absent — never zero-invented"
        );
    }
    assert!(row["ts"].as_str().unwrap().ends_with('Z'));
    assert!(row["wait_time_ms"].as_u64().is_some());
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
        ProxyStats::new(None, Arc::clone(&limiter)).with_adaptive(Some(Arc::clone(&controller))),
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

/// ODD omlx-per-model-limits T2 (S1/S3): the pools are config-declared —
/// a configured model resolves to its own pool (its limiter from the
/// model's effective limits, its own token budget when the block names
/// `max_tokens_per_minute`), an unknown model id never resolves (the map
/// can never be minted from a request body), and a degenerate per-model
/// limit fails the build naming the model, like the default pool's.
#[test]
fn model_pools_resolve_configured_models_and_default_for_the_rest() {
    let mut config = test_config(start_stub_upstream());
    config.limits.models.insert(
        "rrf-dedicated".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(1),
            max_tokens_per_minute: Some(5000),
            ..Default::default()
        },
    );
    config.limits.models.insert(
        "embed-xyz".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(3),
            ..Default::default()
        },
    );
    let pools = ModelPools::build(&config).expect("the configured models build");
    // The configured models resolve to their own pools ...
    let rrf = pools.pool_for("rrf-dedicated").expect("a configured model");
    assert_eq!(rrf.limiter.stats().max_concurrent, 1, "the model's cap");
    assert!(
        rrf.budget.is_some(),
        "the block names TPM: the model carries its own budget"
    );
    let embed = pools.pool_for("embed-xyz").expect("a configured model");
    assert_eq!(embed.limiter.stats().max_concurrent, 3);
    assert!(
        embed.budget.is_none(),
        "a block without TPM uses the default budget"
    );
    // An unknown model id never resolves — the default pool serves it.
    assert!(pools.pool_for("no-such-model").is_none());
    assert_eq!(pools.len(), 2);

    // A degenerate per-model limit fails the build naming the model, the
    // same startup refusal the default pool's config gives.
    let mut bad = test_config(start_stub_upstream());
    bad.limits.models.insert(
        "bad-model".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(0),
            ..Default::default()
        },
    );
    let err = match ModelPools::build(&bad) {
        Ok(_) => panic!("zero capacity must be refused at build, not built"),
        Err(err) => err,
    };
    assert!(err.contains("bad-model"), "{err}");
    assert!(err.contains("max_concurrent"), "{err}");
}

/// ODD omlx-per-model-limits T2 (S4): `/stats`' additive `models` section
/// reports each configured pool's live state — the same limiter fields the
/// top-level section carries, read from that pool's own `Stats` — plus a
/// `tokens` block only when the model carries its own budget. A runtime
/// setter moves the section immediately; an empty (or absent) map means no
/// section at all, byte-identical /stats.
#[test]
fn stats_reports_the_configured_model_pools_live() {
    let mut config = test_config(start_stub_upstream());
    config.limits.models.insert(
        "rrf-dedicated".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(1),
            max_tokens_per_minute: Some(5000),
            ..Default::default()
        },
    );
    config.limits.models.insert(
        "embed-xyz".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(3),
            ..Default::default()
        },
    );
    let pools = Arc::new(ModelPools::build(&config).expect("the configured models build"));
    let stats = ProxyStats::new(None, Arc::new(limiter(4))).with_model_pools(Arc::clone(&pools));

    let snap = stats.snapshot();
    let models = &snap["models"];
    let rrf = &models["rrf-dedicated"];
    assert_eq!(rrf["max_concurrent"], 1);
    assert_eq!(rrf["in_use"], 0);
    assert_eq!(rrf["enforced"], true);
    assert!(
        rrf.get("rpm_limit").is_some(),
        "the section carries every limiter field"
    );
    assert_eq!(rrf["tokens"]["max_tokens_per_minute"], 5000);
    assert_eq!(rrf["tokens"]["reserved"], 0);
    let embed = &models["embed-xyz"];
    assert_eq!(embed["max_concurrent"], 3);
    assert!(
        embed.get("tokens").is_none(),
        "a model without its own budget carries no tokens block"
    );

    // The section is live: a runtime setter on the pool moves it, and the
    // pool's own in-flight counter rides it.
    pools
        .pool_for("rrf-dedicated")
        .expect("configured")
        .limiter
        .set_max_concurrent(2)
        .expect("valid");
    pools
        .pool_for("rrf-dedicated")
        .expect("configured")
        .in_use
        .fetch_add(1, Ordering::Relaxed);
    let snap = stats.snapshot();
    assert_eq!(snap["models"]["rrf-dedicated"]["max_concurrent"], 2);
    assert_eq!(snap["models"]["rrf-dedicated"]["in_use"], 1);

    // No map configured: no section at all (byte-identical /stats).
    let empty = ProxyStats::new(None, Arc::new(limiter(4)));
    assert!(empty.snapshot().get("models").is_none());
}

/// (f) ODD omlx-per-model-limits T2 (S4/S6): `/admin/limits` with `model`
/// tunes the configured pool only — the response reports the affected
/// pool, the default pool never moves; an unknown model id is a 400 naming
/// it and changes nothing; `/admin/limits/reset` with `model` restores
/// that pool from config (the adaptive controller, when any, governs only
/// the default pool and stays untouched by a model reset).
#[test]
fn admin_limits_with_model_tunes_only_that_pool() {
    let default_limiter = Arc::new(limiter(2));
    let mut config = test_config(start_stub_upstream());
    config.limits.models.insert(
        "rrf-dedicated".to_string(),
        crate::config::ModelLimits {
            max_concurrent: Some(1),
            ..Default::default()
        },
    );
    let pools = Arc::new(ModelPools::build(&config).expect("the configured models build"));
    let stats = Arc::new(
        ProxyStats::new(None, Arc::clone(&default_limiter)).with_model_pools(Arc::clone(&pools)),
    );

    // Present: tunes the model pool, and the response reports it.
    let (status, _headers, body, route_result) = admin_route_call(
        config.clone(),
        Arc::clone(&default_limiter),
        Arc::clone(&stats),
        None,
        "/admin/limits",
        Some(r#"{"model":"rrf-dedicated","max_concurrent":3}"#),
    );
    assert_eq!(status, 200, "the model limits call is answered: {body}");
    route_result.expect("the route succeeds");
    assert_eq!(
        pools
            .pool_for("rrf-dedicated")
            .expect("configured")
            .limiter
            .stats()
            .max_concurrent,
        3
    );
    assert_eq!(
        default_limiter.stats().max_concurrent,
        2,
        "the default pool is untouched"
    );
    let response: serde_json::Value = serde_json::from_str(&body).expect("a JSON response");
    assert_eq!(response["limiter"]["max_concurrent"], 3);

    // Unknown model id: 400 naming it, nothing changes.
    let (status, _headers, body, _) = admin_route_call(
        config.clone(),
        Arc::clone(&default_limiter),
        Arc::clone(&stats),
        None,
        "/admin/limits",
        Some(r#"{"model":"no-such-model","max_concurrent":9}"#),
    );
    assert_eq!(status, 400, "the unknown model is refused: {body}");
    assert!(
        body.contains("no-such-model"),
        "the refusal names the unknown model: {body}"
    );
    assert_eq!(
        pools
            .pool_for("rrf-dedicated")
            .expect("configured")
            .limiter
            .stats()
            .max_concurrent,
        3,
        "the refused call changed nothing"
    );

    // Reset restores the model pool from config — only that pool.
    let (status, _headers, body, route_result) = admin_route_call(
        config.clone(),
        Arc::clone(&default_limiter),
        Arc::clone(&stats),
        None,
        "/admin/limits/reset",
        Some(r#"{"model":"rrf-dedicated"}"#),
    );
    assert_eq!(status, 200, "the reset is answered: {body}");
    route_result.expect("the route succeeds");
    assert_eq!(
        pools
            .pool_for("rrf-dedicated")
            .expect("configured")
            .limiter
            .stats()
            .max_concurrent,
        1,
        "the configured model default"
    );
    assert_eq!(
        default_limiter.stats().max_concurrent,
        2,
        "the default pool is untouched by the model reset"
    );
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
        require_tool_signature: false,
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
        guard.require_tool_signature,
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

/// T3b (S3): with the opt-in declared-signature policy on, an unsigned
/// request's signal carries no signature at all (unknown, never the request
/// line); a declared signature still hashes and still counts as a tool call.
#[test]
fn the_loop_guard_require_tool_signature_signal_leaves_unsigned_requests_unknown() {
    let mut guard_config = repeat_guard(3, None);
    guard_config.require_tool_signature = true;
    let guard = loop_guard_state(&guard_config);
    let bare = http::RequestHead {
        method: "POST".to_string(),
        path: "/v1/chat/completions".to_string(),
        headers: Vec::new(),
    };
    let signal = loop_guard_signal(&guard, &bare, "/v1/chat/completions", None);
    assert_eq!(
        signal.tool_signature_hash, None,
        "an unsigned request stays unknown under the declared-signature policy"
    );
    assert_eq!(signal.tool_count, 0);
    // A declared signature still hashes as before.
    let head = http::RequestHead {
        method: "POST".to_string(),
        path: "/v1/chat/completions".to_string(),
        headers: vec![(
            "X-Omlx-Tool-Signature".to_string(),
            "grep -rn x".to_string(),
        )],
    };
    let declared = loop_guard_signal(&guard, &head, "/v1/chat/completions", None);
    assert!(declared.tool_signature_hash.is_some());
    assert_eq!(declared.tool_count, 1);
}

/// T3b (S3): the opt-in declared-signature policy in the wire behavior — with
/// `require_tool_signature`, six identical unsigned POSTs to one path never
/// false-repeat (the reproduction: threshold 3, stop_after 6), while declared
/// signatures keep the full contract (inject at 3, stop at 6).
#[test]
fn the_loop_guard_require_tool_signature_treats_unsigned_traffic_as_unknown() {
    let (stub_port, received) = start_counting_stub_upstream();
    let mut guard_config = repeat_guard(3, Some(6));
    guard_config.require_tool_signature = true;
    let config = loop_guard_test_config(stub_port, guard_config.clone());
    let limiter = Arc::new(limiter(2));
    let guard = loop_guard_state(&guard_config);
    let stats = Arc::new(
        ProxyStats::new(None, Arc::clone(&limiter)).with_loop_guard(Some(Arc::clone(&guard))),
    );
    let body = r#"{"model":"m","messages":[]}"#;
    // Six identical unsigned requests on one path: unknown, never a false run.
    for i in 1..=6 {
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            None,
        );
        assert_eq!(
            status, 200,
            "unsigned request {i} must be proxied: {body_text}"
        );
        result.expect("the route succeeds");
        assert_eq!(
            header_of(&headers, "x-omlx-loop-guard"),
            None,
            "unsigned request {i} must never fire under the declared-signature policy"
        );
    }
    // Declared signatures keep the full contract: inject from the third,
    // stop at the sixth.
    for i in 1..=6 {
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            Some("same-tool"),
        );
        match i {
            6 => {
                assert_eq!(
                    status, 409,
                    "the sixth identical signature must stop: {body_text}"
                );
                assert_eq!(header_of(&headers, "x-omlx-loop-guard"), Some("stop"));
                assert!(result.is_err(), "the route reports the refusal");
            }
            3..=5 => {
                assert_eq!(
                    status, 200,
                    "the stub answers through the proxy: {body_text}"
                );
                assert_eq!(
                    header_of(&headers, "x-omlx-loop-guard"),
                    Some("inject"),
                    "the {i}th identical signature injects"
                );
                result.expect("the route succeeds");
            }
            _ => {
                assert_eq!(
                    status, 200,
                    "the stub answers through the proxy: {body_text}"
                );
                assert_eq!(
                    header_of(&headers, "x-omlx-loop-guard"),
                    None,
                    "declared request {i} is below the threshold"
                );
                result.expect("the route succeeds");
            }
        }
    }
    // The stop refusal never reached the upstream: six unsigned + five signed.
    assert_eq!(
        received.load(Ordering::Relaxed),
        11,
        "the stop must refuse before the upstream"
    );
}

/// T3b (S3) PRESERVE: the legacy default is unchanged — with the knob off,
/// an unsigned request still signs with the request line, so three identical
/// unsigned requests on one path inject at threshold 3.
#[test]
fn the_loop_guard_unsigned_request_line_fallback_is_the_default() {
    let stub_port = start_stub_upstream();
    let guard_config = repeat_guard(3, None);
    let config = loop_guard_test_config(stub_port, guard_config.clone());
    let limiter = Arc::new(limiter(2));
    let guard = loop_guard_state(&guard_config);
    let stats = Arc::new(
        ProxyStats::new(None, Arc::clone(&limiter)).with_loop_guard(Some(Arc::clone(&guard))),
    );
    let body = r#"{"model":"m","messages":[]}"#;
    for i in 1..=2 {
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            None,
        );
        assert_eq!(
            status, 200,
            "unsigned request {i} must be proxied: {body_text}"
        );
        result.expect("the route succeeds");
        assert_eq!(
            header_of(&headers, "x-omlx-loop-guard"),
            None,
            "unsigned request {i} is below the threshold"
        );
    }
    let (status, headers, body_text, result) = route_post(config, limiter, stats, body, None);
    assert_eq!(
        status, 200,
        "the stub answers through the proxy: {body_text}"
    );
    result.expect("the route succeeds");
    assert_eq!(
        header_of(&headers, "x-omlx-loop-guard"),
        Some("inject"),
        "the third identical unsigned request injects on the request-line fallback"
    );
}

/// ODD loop-guard-adapter T2 (S3): a `LoopGuardConfig` with the cycle
/// detector selected at the given parameters — the shape the behavior
/// tests below drive. `max_period` 2 keeps the prerequisite
/// (`max_period * min_repetitions - 1` = 3) met by the fourth request, so
/// the A-B-A-B tests fire where they are meant to.
fn cycle_guard(
    min_repetitions: usize,
    max_period: usize,
    stop_after: Option<usize>,
) -> crate::config::LoopGuardConfig {
    crate::config::LoopGuardConfig {
        enabled: true,
        provider: "omlx".to_string(),
        inject_prompt: crate::config::DEFAULT_LOOP_GUARD_INJECT_PROMPT.to_string(),
        require_tool_signature: false,
        detectors: crate::config::LoopGuardDetectors {
            cycle: Some(crate::config::CycleConfig {
                min_repetitions,
                max_period,
                stop_after,
            }),
            ..Default::default()
        },
    }
}

/// ODD loop-guard-adapter T2 (S3/S7): the cycle detector injects on an
/// A-B-A-B cycle of declared signatures — the fourth request closes the
/// second repetition (prerequisite 3 with `max_period` 2): the additive
/// `X-Omlx-Loop-Guard: inject` header rides the proxied answer, the body is
/// never rewritten, and /stats reports the verdict additively.
#[test]
fn the_cycle_detector_injects_on_an_abab_cycle() {
    let stub_port = start_stub_upstream();
    let guard_config = cycle_guard(2, 2, None);
    let config = loop_guard_test_config(stub_port, guard_config.clone());
    let limiter = Arc::new(limiter(2));
    let guard = loop_guard_state(&guard_config);
    let stats = Arc::new(
        ProxyStats::new(None, Arc::clone(&limiter)).with_loop_guard(Some(Arc::clone(&guard))),
    );
    let body = r#"{"model":"m","messages":[]}"#;
    // Declared signatures A and B; requests 1-3 (A, B, A) observe — the
    // prerequisite (3 history entries) is met only at the fourth request.
    let sigs = ["grep -a", "grep -b", "grep -a"];
    for (i, sig) in sigs.iter().copied().enumerate() {
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            Some(sig),
        );
        assert_eq!(
            status,
            200,
            "request {} must be proxied: {body_text}",
            i + 1
        );
        result.expect("the route succeeds");
        assert_eq!(
            header_of(&headers, "x-omlx-loop-guard"),
            None,
            "request {} is below the firing point",
            i + 1
        );
    }
    // Request 4 (B) closes the second repetition of the 2-step block: the
    // additive header rides the proxied answer, the body passes through
    // untouched.
    let (status, headers, body_text, result) =
        route_post(config, limiter, stats.clone(), body, Some("grep -b"));
    assert_eq!(
        status, 200,
        "the stub answers through the proxy: {body_text}"
    );
    result.expect("the route succeeds");
    assert_eq!(
        header_of(&headers, "x-omlx-loop-guard"),
        Some("inject"),
        "the fourth request closes 2 repetitions of the A-B-A-B cycle"
    );
    assert!(
        body_text.contains("{\"ok\":true}"),
        "the body is never rewritten"
    );
    // /stats reports the verdict additively.
    let snap = stats.snapshot();
    let section = &snap["loop_guard"];
    assert_eq!(section["enabled"], true);
    assert_eq!(section["last_action"], "inject");
    assert!(section["last_reason"].is_null());
    assert_eq!(section["evaluations"], 4);
    assert_eq!(section["detectors"], json!(["cycle"]));
    assert_eq!(section["fired"]["cycle"], 1);
    // The legacy fields keep their own values.
    assert_eq!(snap["requests_served"], 4);
    assert_eq!(snap["common"]["requests_total"], 4);
}

/// ODD loop-guard-adapter T2 (S3/S7): the cycle detector stops with
/// `stop_after` — the fourth request closes the second repetition and the
/// stop threshold is reached: 409 + the proxy's error shape + the stop
/// marker, no lease and no upstream contact.
#[test]
fn the_cycle_detector_stops_at_stop_after_without_contacting_the_upstream() {
    let (stub_port, received) = start_counting_stub_upstream();
    let guard_config = cycle_guard(2, 2, Some(2));
    let config = loop_guard_test_config(stub_port, guard_config.clone());
    let limiter = Arc::new(limiter(2));
    let guard = loop_guard_state(&guard_config);
    let stats = Arc::new(
        ProxyStats::new(None, Arc::clone(&limiter)).with_loop_guard(Some(Arc::clone(&guard))),
    );
    let body = r#"{"model":"m","messages":[]}"#;
    // Requests 1-3 (A, B, A) observe, upstream reached.
    let sigs = ["grep -a", "grep -b", "grep -a"];
    for (i, sig) in sigs.iter().copied().enumerate() {
        let (status, headers, body_text, result) = route_post(
            config.clone(),
            Arc::clone(&limiter),
            Arc::clone(&stats),
            body,
            Some(sig),
        );
        assert_eq!(
            status,
            200,
            "request {} must be proxied: {body_text}",
            i + 1
        );
        result.expect("the route succeeds");
        assert!(header_of(&headers, "x-omlx-loop-guard").is_none());
    }
    // Request 4 (B): the repetitions reach stop_after 2 → stop.
    let (status, headers, body_text, result) =
        route_post(config, limiter, stats.clone(), body, Some("grep -b"));
    assert_eq!(
        status, 409,
        "the stop action refuses the admission: {body_text}"
    );
    assert_eq!(header_of(&headers, "x-omlx-loop-guard"), Some("stop"));
    let response: serde_json::Value = serde_json::from_str(&body_text).expect("a JSON refusal");
    let reason = response["error"]["message"].as_str().expect("the reason");
    assert!(reason.contains("repetitions"), "{reason}");
    assert!(reason.contains("stop threshold 2"), "{reason}");
    assert!(result.is_err(), "the route reports the refusal");
    // The refusal never reached the upstream: only the first three did.
    assert_eq!(
        received.load(Ordering::Relaxed),
        3,
        "the stop refused before the upstream"
    );
    // /stats reports the stop additively.
    let snap = stats.snapshot();
    let section = &snap["loop_guard"];
    assert_eq!(section["last_action"], "stop");
    assert_eq!(section["last_reason"], reason);
    assert_eq!(section["evaluations"], 4);
    assert_eq!(section["detectors"], json!(["cycle"]));
    assert_eq!(section["fired"]["cycle"], 1);
}

/// ODD loop-guard-adapter T2 (S6): the /stats `loop_guard` section gains
/// the additive `detectors` array (the active detector names in evaluation
/// order) and `fired` object (each active detector's non-Observe verdict
/// count, 0 before any fire); every existing key keeps its own value.
#[test]
fn the_stats_loop_guard_section_carries_detectors_and_fired() {
    // A guard with two selected detectors: the names follow the fixed
    // evaluation order — cycle after the detectors selected before it.
    let mut guard_config = repeat_guard(3, None);
    guard_config.detectors.cycle = Some(crate::config::CycleConfig {
        min_repetitions: 2,
        max_period: 2,
        stop_after: None,
    });
    let guard = loop_guard_state(&guard_config);
    let stats = ProxyStats::new(None, Arc::new(limiter(2))).with_loop_guard(Some(guard));
    let snap = stats.snapshot();
    let section = &snap["loop_guard"];
    // Before any fire: every active detector present, 0.
    assert_eq!(
        section["detectors"],
        json!(["repeat-signature", "cycle"]),
        "the detectors follow the evaluation order"
    );
    assert_eq!(section["fired"]["repeat-signature"], 0);
    assert_eq!(section["fired"]["cycle"], 0);
    // The existing keys keep their own values.
    assert_eq!(section["enabled"], true);
    assert_eq!(section["provider"], "omlx");
    assert_eq!(section["last_action"], "observe");
    assert!(section["last_reason"].is_null());
    assert_eq!(section["evaluations"], 0);
    // The legacy fields keep their own values.
    assert_eq!(snap["requests_served"], 0);
    assert!(snap["common"]["requests_total"].is_number());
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
