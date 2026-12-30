//! The detector contract: pure, deterministic, object-safe.

use crate::signal::Signal;
use crate::verdict::LoopVerdict;

/// A pure loop detector: signals in, [`LoopVerdict`] out.
///
/// Implementations must not perform I/O, spawn threads, read a clock of
/// their own, or read anything beyond the supplied [`Signal`]s. All timing
/// comes from the caller-injected `Signal::timestamp`. The trait is
/// object-safe so detectors compose as `&dyn LoopDetector` /
/// `Box<dyn LoopDetector>` inside a [`crate::LoopPolicy`].
pub trait LoopDetector: Send + Sync {
    /// Stable detector name, reported in [`LoopVerdict::detector`].
    fn name(&self) -> &'static str;

    /// Evaluate the current `signal` against the chronological `history` of
    /// earlier signals (which does NOT include `signal` itself).
    fn evaluate(&self, signal: &Signal, history: &[Signal]) -> LoopVerdict;

    /// The number of history entries this detector needs before it can
    /// evaluate meaningfully (prerequisite gating). Default `0`: the
    /// detector participates in every evaluation. A [`crate::LoopPolicy`]
    /// skips a detector whose `min_history` exceeds the supplied history
    /// length — the detector is not called. Keeping this a default method
    /// (no type parameters) preserves the trait's object safety.
    fn min_history(&self) -> usize {
        0
    }
}
