//! Response streaming: the bounded tail ring, the usage-block extraction
//! over it, and the flush-per-chunk client writer.

use std::borrow::Cow;
use std::io::Write;
use std::net::TcpStream;
use std::time::Instant;

use super::server::CLIENT_WRITE_TIMEOUT;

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
pub(super) struct TailRing {
    /// The configured capacity: the retained content never exceeds it.
    capacity: usize,
    /// The backing buffer: empty at construction, grown with the data it
    /// retains up to `capacity` (R2-C) — every byte in it is retained stream
    /// content, never zero-fill padding.
    pub(super) buf: Vec<u8>,
    /// The write position: also the logical start of the retained content
    /// once the ring has wrapped (the oldest byte sits there).
    pos: usize,
    /// The retained bytes, at most `capacity`.
    pub(super) count: usize,
}

impl TailRing {
    pub(super) fn new(capacity: usize) -> Self {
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
    pub(super) fn push(&mut self, chunk: &[u8]) {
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
    pub(super) fn segments(&self) -> (&[u8], &[u8]) {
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
pub(super) struct Usage {
    pub(super) prompt_tokens: u64,
    pub(super) completion_tokens: u64,
    pub(super) reasoning_tokens: u64,
    pub(super) cached_tokens: u64,
}

/// The byte pattern the usage extractor searches for: the `"usage"` JSON key.
pub(super) const USAGE_KEY: &[u8] = b"\"usage\"";

/// Best-effort usage extraction from the retained tail of a response stream
/// (S3): the linear entry the existing tests pin — extraction over one
/// contiguous tail, the shape the drain implementation kept. The production
/// path is [`usage_from_segments`], which reads the ring's logical view
/// without copying it; this stays as the differential anchor, test-only.
#[cfg(test)]
pub(super) fn usage_from_tail(tail: &[u8]) -> Option<Usage> {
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
///
/// A streaming provider may emit usage per chunk: the LAST parseable block
/// is authoritative (nan's `authoritativeUsage` reads the region of the last
/// usage object, `providers/nan/internal/telemetry/telemetry.go`), and a
/// superseded early block never reaches the record. A block that cannot
/// parse (no token counts) does not mask the last parseable one — the best
/// evidence in the tail wins, never a fabricated count.
pub(super) fn usage_from_segments(first: &[u8], second: &[u8]) -> Option<Usage> {
    let mut search_from = 0;
    let mut latest = None;
    while let Some(key_at) = find_usage_key(first, second, search_from) {
        if let Some(usage) = usage_after_key(first, second, key_at) {
            latest = Some(usage);
        }
        search_from = key_at + USAGE_KEY.len();
    }
    latest
}

/// Find the next `"usage"` key at or after `from`, across up to two
/// segments: the match may straddle the segment boundary.
pub(super) fn find_usage_key(first: &[u8], second: &[u8], from: usize) -> Option<usize> {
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
pub(super) fn segment_byte(first: &[u8], second: &[u8], at: usize) -> Option<u8> {
    if at < first.len() {
        first.get(at).copied()
    } else {
        second.get(at.checked_sub(first.len())?).copied()
    }
}

/// Parse the JSON object that follows a `"usage"` key, scanning braces while
/// respecting strings and escapes — over the logical view, byte by byte, so
/// the wrap point is transparent.
pub(super) fn usage_after_key(first: &[u8], second: &[u8], from: usize) -> Option<Usage> {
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
pub(super) fn object_bytes<'a>(
    first: &'a [u8],
    second: &'a [u8],
    from: usize,
    to: usize,
) -> Cow<'a, [u8]> {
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
pub(super) struct FlushWriter<'a> {
    pub(super) stream: &'a mut TcpStream,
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
