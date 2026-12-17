//! Configuration errors for loop-guard.
//!
//! Every detector and the policy layer validate their thresholds at
//! construction time; invalid configuration is rejected with a named
//! variant instead of failing later at evaluation time.

use std::fmt;

/// Named configuration error returned by detector and policy constructors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// A policy or registry was given an empty provider name.
    EmptyProviderName,
    /// Two policies were registered for the same provider key.
    DuplicateProvider {
        /// The duplicated provider key.
        provider: String,
    },
    /// A break prompt was empty; `Inject` must carry actionable text.
    EmptyBreakPrompt,
    /// A repeat threshold below 2 can never distinguish a run from a single call.
    RepeatThresholdTooLow {
        /// The rejected threshold.
        threshold: usize,
    },
    /// A stop threshold below the firing threshold can never be reached first.
    StopThresholdBelowThreshold {
        /// The rejected stop threshold.
        stop: usize,
        /// The firing threshold it must be at least.
        threshold: usize,
    },
    /// A burn-rate window of zero duration would admit nothing.
    ZeroWindow,
    /// A burn-rate token threshold of zero would fire on unknown burn.
    ZeroTokenThreshold,
    /// A no-progress span limit of zero would fire on the first signal.
    ZeroSpan,
    /// A no-progress stop threshold below the span limits can never be reached first.
    StopThresholdBelowSpan {
        /// The rejected stop threshold.
        stop: u64,
        /// The largest span limit it must be at least.
        span: u64,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::EmptyProviderName => write!(f, "provider name must not be empty"),
            ConfigError::DuplicateProvider { provider } => {
                write!(f, "duplicate policy for provider '{provider}'")
            }
            ConfigError::EmptyBreakPrompt => write!(f, "break prompt must not be empty"),
            ConfigError::RepeatThresholdTooLow { threshold } => {
                write!(f, "repeat threshold must be >= 2, got {threshold}")
            }
            ConfigError::StopThresholdBelowThreshold { stop, threshold } => write!(
                f,
                "stop threshold {stop} must be >= repeat threshold {threshold}"
            ),
            ConfigError::ZeroWindow => write!(f, "burn-rate window must be > 0"),
            ConfigError::ZeroTokenThreshold => write!(f, "burn-rate token threshold must be > 0"),
            ConfigError::ZeroSpan => write!(f, "no-progress span limits must be > 0"),
            ConfigError::StopThresholdBelowSpan { stop, span } => {
                write!(f, "stop threshold {stop} must be >= span limit {span}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}
