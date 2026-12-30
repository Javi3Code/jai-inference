//! The opt-in loop guard: the bounded signal history, the policy
//! evaluation runtime and the signal construction.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde_json::json;

use crate::http;
use loop_guard::{LoopAction, LoopPolicy, LoopVerdict, Signal};

use super::telemetry::heuristic_tokens;

/// The bounded signal history the loop guard evaluates against: the most
/// recent signals, oldest first. The repeat-signature and burn-rate
/// detectors only look back a few entries; the bound keeps the memory flat
/// regardless of how long the proxy runs. Crate-visible (ODD
/// loop-guard-adapter T5): the config layer references this bound to refuse
/// a cycle block whose prerequisite cannot fit the history — the single
/// source of truth for the bound, never a duplicated constant.
pub(crate) const LOOP_GUARD_HISTORY: usize = 64;

/// The loop-guard runtime state: the configured policy, the bounded signal
/// history, and the /stats observability counters. Opt-in — `ProxyStats`
/// holds `None` (the default) and the proxy behaves byte-identically to a
/// build without it.
pub(super) struct LoopGuardState {
    /// The composed policy evaluated on every serving request.
    pub(super) policy: LoopPolicy,
    /// The opt-in declared-signature policy (T3b, S3): when true, an unsigned
    /// request stays unknown instead of signing with the request line.
    require_tool_signature: bool,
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
    /// The active detector names in evaluation order, read from the policy
    /// (ODD loop-guard-adapter T2, S6): the /stats `detectors` report — the
    /// policy is the order source of truth, never a duplicated configured
    /// order.
    detectors: Vec<&'static str>,
    /// Per-detector counts of non-`Observe` verdicts (S6): one entry per
    /// active detector, initialized to 0, bounded by the fixed detector set
    /// (≤ 4 keys). No payload or conversation content — names and counts
    /// only.
    fired: Mutex<BTreeMap<String, u64>>,
}

impl LoopGuardState {
    pub(super) fn new(policy: LoopPolicy, require_tool_signature: bool) -> Self {
        let provider = policy.provider().to_string();
        // The active detector names in evaluation order, read from the policy
        // (S6); every active detector starts at 0 fired.
        let detectors = policy.detector_names();
        let mut fired = BTreeMap::new();
        for name in &detectors {
            fired.insert((*name).to_string(), 0);
        }
        Self {
            policy,
            require_tool_signature,
            provider,
            start: Instant::now(),
            history: Mutex::new(VecDeque::with_capacity(LOOP_GUARD_HISTORY)),
            turns: AtomicU64::new(0),
            tools: AtomicU64::new(0),
            evaluations: AtomicU64::new(0),
            last_action: Mutex::new(None),
            last_reason: Mutex::new(None),
            detectors,
            fired: Mutex::new(fired),
        }
    }

    /// The chronological history of recent signals (excluding the current
    /// one), for the policy evaluation.
    pub(super) fn history_snapshot(&self) -> Vec<Signal> {
        self.history
            .lock()
            .map(|history| history.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Record one evaluated request: the signal joins the bounded history,
    /// the evaluation count advances, and the verdict's action becomes the
    /// /stats `last_action` (a stop's reason the `last_reason`).
    pub(super) fn record(&self, signal: Signal, verdict: &LoopVerdict) {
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
        // Per-detector diagnostics (S6): a non-Observe verdict counts for
        // the detector that produced it — names and counts only, never
        // payload content. The map stays bounded: verdicts only come from
        // the composed detectors, so every key is an active detector name.
        if !verdict.is_observe() {
            if let Ok(mut fired) = self.fired.lock() {
                *fired.entry(verdict.detector.to_string()).or_insert(0) += 1;
            }
        }
    }

    /// The /stats `loop_guard` section (additive): the guard's state. The
    /// `detectors` array and `fired` object are additive (ODD
    /// loop-guard-adapter T2, S6): the active detector names in evaluation
    /// order and each active detector's count of non-Observe verdicts (0
    /// before any fire); every existing key keeps its own value.
    pub(super) fn snapshot_section(&self) -> serde_json::Value {
        let detectors = self
            .detectors
            .iter()
            .map(|name| serde_json::Value::from(*name))
            .collect::<Vec<_>>();
        let fired = self
            .fired
            .lock()
            .ok()
            .map(|fired| {
                fired
                    .iter()
                    .map(|(name, count)| (name.clone(), serde_json::Value::from(*count)))
                    .collect::<serde_json::Map<String, serde_json::Value>>()
            })
            .unwrap_or_default();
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
            "detectors": detectors,
            "fired": fired,
        })
    }
}

/// Hash one tool-call signature string into the `u64` the detectors compare.
/// Deterministic within a process (the std hasher with fixed keys): the same
/// signature always hashes the same, so the repeat detector sees a run.
pub(super) fn hash_tool_signature(text: &str) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::hash::DefaultHasher::new();
    hasher.write(text.as_bytes());
    hasher.finish()
}

/// Build the signal for one serving request from data the proxy already has
/// (S5): the tool-signature hash — the client-declared `X-Omlx-Tool-Signature`
/// header when present; without it, the request line (`METHOD path`) stands in
/// as the signature, unless the opt-in declared-signature policy
/// (`require_tool_signature`, T3b/S3) keeps the request unknown instead — the
/// detectors' unknown handling then breaks the run instead of counting a false
/// repeat; the proxy-observed turn and tool counters; the documented chars/4
/// body estimate as `tokens_in` (unknown output stays `None`); and a
/// caller-injected monotonic timestamp. Conversation contents are never
/// parsed; unknown fields stay `None`, never 0.
pub(super) fn loop_guard_signal(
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
        // The declared-signature policy: an unsigned request is unknown, never
        // the request line — the detectors break the run on unknown.
        None if state.require_tool_signature => None,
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
