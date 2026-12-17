//! The signal contract: everything a detector is allowed to know about a
//! request/turn, supplied by the caller. Detectors never read conversation
//! contents, credentials or a clock of their own — unknown is `None`, never 0.

use std::time::Duration;

/// One observation of agent/tool activity, supplied by the adapter or proxy.
///
/// Every field the caller cannot know is `None` (unknown ≠ 0). The
/// `timestamp` is a monotonic `Duration` chosen by the caller (for example
/// `Instant::elapsed()` at the call site); detectors only compare timestamps
/// relatively and never read a wall clock themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signal {
    /// Hash of the tool call signature (command + key arguments). `None`
    /// when the caller cannot compute one.
    pub tool_signature_hash: Option<u64>,
    /// Monotonic turn index reported by the provider/agent.
    pub turn_index: u64,
    /// Total tool calls observed so far.
    pub tool_count: u64,
    /// Input tokens consumed by this signal, if known.
    pub tokens_in: Option<u64>,
    /// Output tokens consumed by this signal, if known.
    pub tokens_out: Option<u64>,
    /// Caller-injected monotonic timestamp of this signal.
    pub timestamp: Duration,
}

impl Signal {
    /// A new signal with unknown signature and token counts.
    pub fn new(turn_index: u64, tool_count: u64, timestamp: Duration) -> Self {
        Self {
            tool_signature_hash: None,
            turn_index,
            tool_count,
            tokens_in: None,
            tokens_out: None,
            timestamp,
        }
    }
}
