//! Verdicts: the action contract detectors return. A verdict never mutates a
//! conversation — `Inject` carries the break-prompt text only, and the
//! adapter/proxy decides how (or whether) to deliver it.

/// The action a verdict asks the caller to take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopAction {
    /// Record only; no intervention.
    Observe,
    /// Suggest injecting a break prompt. Carries the prompt TEXT only; the
    /// crate never writes into a conversation.
    Inject {
        /// The break prompt the adapter may append on the next request.
        prompt: String,
    },
    /// Refuse the next admission.
    Stop {
        /// Human-readable reason for the stop.
        reason: String,
    },
}

/// One measured fact behind a verdict: what was observed vs. the configured
/// threshold that fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evidence {
    /// Stable metric name (for example `consecutive_identical_signatures`).
    pub metric: &'static str,
    /// The observed value.
    pub observed: u64,
    /// The threshold that produced the verdict.
    pub threshold: u64,
}

/// A detector's answer for one signal: action + detector name + evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopVerdict {
    /// The requested action.
    pub action: LoopAction,
    /// Name of the detector that produced the verdict (empty for the default
    /// observe verdict).
    pub detector: &'static str,
    /// Counts/thresholds behind the verdict; empty for [`LoopVerdict::observe`].
    pub evidence: Vec<Evidence>,
}

impl LoopVerdict {
    /// The default verdict: observe only, no evidence.
    pub fn observe() -> Self {
        Self {
            action: LoopAction::Observe,
            detector: "",
            evidence: Vec::new(),
        }
    }

    /// True when the verdict requests no intervention.
    pub fn is_observe(&self) -> bool {
        matches!(self.action, LoopAction::Observe)
    }
}
