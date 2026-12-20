//! Admission control: the sliding token budget and its reservations, the
//! token-estimate scans, request-line hygiene, the aggregate in-flight body
//! budget, the inbound body read and the refusal drain.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config;
use crate::http;

use super::telemetry::heuristic_tokens;

/// A sliding one-minute token budget — the LiteLLM `tpm_limit` pattern:
/// reserve the estimate before the request touches the upstream, settle the
/// real charge when the exchange ends. Agent turns vary by three orders of
/// magnitude (a 30-token tool ping vs a 40K-token context turn); RPM and
/// concurrency treat them as equal, so one heavy session starves the rest.
/// The budget makes each turn pay for what it consumes.
pub(super) struct TokenBudget {
    pub(super) max_tokens_per_minute: usize,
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
    pub(super) fn new(max_tokens_per_minute: usize) -> Self {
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
    pub(super) fn with_timings(mut self, window: Duration, poll: Duration) -> Self {
        self.window = window;
        self.poll = poll;
        self
    }

    /// Set the wait deadline (S9/F3 config drift); the default equals the
    /// documented finite literal.
    pub(super) fn with_wait_deadline(mut self, wait: Duration) -> Self {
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
    pub(super) fn reserve(&self, estimate: u64) -> Option<Reservation<'_>> {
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
    pub(super) fn reserved(&self) -> u64 {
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
pub(super) struct Reservation<'a> {
    budget: &'a TokenBudget,
    id: u64,
    settled: Cell<bool>,
}

impl Reservation<'_> {
    /// Settle: replace the estimate with the real charge and detach the
    /// entry, so it ages out of the window one minute after the request was
    /// admitted (the sliding-window reading of the budget) instead of being
    /// refunded when the frame ends.
    pub(super) fn settle(&self, actual: u64) {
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
pub(super) struct TokenAdmission<'a> {
    reservation: Option<Reservation<'a>>,
    prompt_estimate: u64,
}

impl<'a> TokenAdmission<'a> {
    /// S6: the reservation estimate arrives precomputed — the request path
    /// read it from the body's one parse before any clamp rewrite consumed
    /// it — so the admission never re-reads the body. `prompt_estimate` is
    /// the chars/4 body estimate the settlement adds the completion charge
    /// to; a bodyless request carries 0.
    pub(super) fn new(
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
    pub(super) fn settle(&mut self, completion_tokens: u64) {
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
pub(super) fn estimate_request_tokens(body: Option<&[u8]>, completion_reserve: u64) -> u64 {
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
pub(super) fn parsed_estimate(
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
pub(super) fn full_parse_max_tokens(body: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("max_tokens").and_then(|max| max.as_u64()))
}

/// What the targeted `max_tokens` scan found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MaxTokensScan {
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
pub(super) fn scan_max_tokens(body: &[u8]) -> MaxTokensScan {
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
pub(super) fn number_after_colon(rest: &[u8]) -> Option<u64> {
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
pub(super) fn is_safe_target_byte(byte: u8) -> bool {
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
pub(super) fn validate_request_line(method: &str, path: &str) -> Result<(), String> {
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

/// S10 (F10): the aggregate in-flight request-body budget. Every request
/// body the proxy buffers takes its bytes from this shared bound, so N
/// concurrent bodies cost at most `max` bytes resident instead of N × the
/// per-request cap. Lock-free, like the connection gate: a take is one
/// atomic fetch against the bound, and the guard releases the bytes when
/// the request frame ends, on every path. A take the remaining budget
/// cannot cover is refused — the request is answered 503, never queued — so
/// a flood of large bodies cannot exhaust memory.
pub(super) struct BodyBudget {
    live: AtomicUsize,
    max: usize,
}

impl BodyBudget {
    pub(super) fn new(max: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            max,
        }
    }

    /// Take `bytes` worth of budget, or `None` when the aggregate would
    /// exceed the bound. The guard carries its own borrow, so it can live
    /// in the request frame.
    pub(super) fn try_take(&self, bytes: usize) -> Option<BodyGuard<'_>> {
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
    pub(super) fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

/// Releases one request's body bytes when the frame ends, on every path.
pub(super) struct BodyGuard<'a> {
    budget: &'a BodyBudget,
    bytes: usize,
}

impl Drop for BodyGuard<'_> {
    fn drop(&mut self) {
        self.budget.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// A client-side failure the proxy can still answer with a status code.
pub(super) type ClientError = (u16, String);

/// The result of one inbound body read: the bytes plus the budget guard
/// holding them until the request frame ends, or `None` when the request
/// carries no body (the admin surface, and the unit-test default) reads
/// unbounded.
pub(super) type BodyRead<'a> = Result<Option<(Vec<u8>, Option<BodyGuard<'a>>)>, ClientError>;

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
pub(super) fn read_request_body<'a, R: BufRead>(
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
pub(super) const DRAIN_CAP: usize = 1024 * 1024;

/// S5: the most time a refusal waits for the announced body. A client that
/// trickles the body or never sends it must not hold the serving thread (and
/// the refusal answer) indefinitely; past the deadline the drain stops and the
/// close follows.
pub(super) const DRAIN_DEADLINE: Duration = Duration::from_millis(100);

/// S5: the socket read slice of the drain — short enough that the deadline is
/// honored for a client that never sends the announced body, long enough that
/// a body already in flight is consumed without per-byte polling.
pub(super) const DRAIN_POLL: Duration = Duration::from_millis(25);

/// Drain the announced request body before a refusal closes the connection
/// (S5): read and discard up to `min(announced, DRAIN_CAP)` bytes, bounded by
/// `DRAIN_DEADLINE`, so the close is a clean FIN and the client receives the
/// well-formed refusal body (503/413) instead of an RST-truncated empty one.
/// Beyond the cap or the deadline the close stays as it was. Best effort: a
/// read error or an EOF ends the drain and the close follows regardless.
pub(super) fn drain_announced_body(reader: &mut BufReader<TcpStream>, head: &http::RequestHead) {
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
