//! Policy composition: a `LoopPolicy` holds an ordered list of detectors and
//! returns the first non-Observe verdict. A `LoopPolicyRegistry` maps
//! provider keys (omlx, nan, custom, …) to policies; unknown providers fall
//! back to an observe-only default, so nothing fires until configured.

use std::collections::BTreeMap;

use crate::detector::LoopDetector;
use crate::detectors::CycleDetector;
use crate::error::ConfigError;
use crate::signal::Signal;
use crate::verdict::LoopVerdict;

/// An ordered composition of detectors for one provider.
///
/// Evaluation is composition, not inheritance: detectors are evaluated in
/// order and the first non-Observe verdict wins; with no detector firing the
/// policy returns the default Observe verdict.
pub struct LoopPolicy {
    provider: String,
    detectors: Vec<Box<dyn LoopDetector>>,
}

impl LoopPolicy {
    /// Start building a policy for `provider`.
    pub fn builder(provider: &str) -> LoopPolicyBuilder {
        LoopPolicyBuilder {
            provider: provider.to_string(),
            detectors: Vec::new(),
            pending_error: None,
        }
    }

    /// A policy with no detectors: always Observe. This is the additive
    /// default — no behavior change until configured.
    pub fn observe_only(provider: &str) -> Self {
        Self {
            provider: provider.to_string(),
            detectors: Vec::new(),
        }
    }

    /// The provider key this policy belongs to.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Number of composed detectors.
    pub fn detector_count(&self) -> usize {
        self.detectors.len()
    }

    /// The names of the composed detectors in evaluation order (ODD
    /// loop-guard-adapter T2): the order source of truth for consumer
    /// diagnostics (the `/stats` `detectors` report) — a consumer reads the
    /// policy instead of duplicating the configured order.
    pub fn detector_names(&self) -> Vec<&'static str> {
        self.detectors
            .iter()
            .map(|detector| detector.name())
            .collect()
    }

    /// Evaluate `signal` against `history` (chronological, excluding
    /// `signal`); returns the first non-Observe verdict, or Observe.
    ///
    /// Prerequisite gating (ODD loop-guard-adapter S4): a detector whose
    /// [`LoopDetector::min_history`] exceeds `history.len()` is skipped —
    /// the detector is not called and contributes nothing. The original
    /// detectors declare no prerequisite (`min_history` 0) and evaluate
    /// exactly as before.
    pub fn evaluate(&self, signal: &Signal, history: &[Signal]) -> LoopVerdict {
        for detector in &self.detectors {
            if detector.min_history() > history.len() {
                continue;
            }
            let verdict = detector.evaluate(signal, history);
            if !verdict.is_observe() {
                return verdict;
            }
        }
        LoopVerdict::observe()
    }
}

/// Builder for [`LoopPolicy`]; validates the provider name at `try_build`.
pub struct LoopPolicyBuilder {
    provider: String,
    detectors: Vec<Box<dyn LoopDetector>>,
    pending_error: Option<ConfigError>,
}

impl LoopPolicyBuilder {
    /// Append a concrete detector to the composition (evaluated in order).
    pub fn add_detector(mut self, detector: impl LoopDetector + 'static) -> Self {
        self.detectors.push(Box::new(detector));
        self
    }

    /// Append an already-boxed detector (for detectors built dynamically).
    pub fn add_boxed_detector(mut self, detector: Box<dyn LoopDetector>) -> Self {
        self.detectors.push(detector);
        self
    }

    /// Append a [`CycleDetector`] with explicit configuration — the additive
    /// cycle detector (A-B-A-B and longer cycles), evaluated after the
    /// detectors already composed. Invalid configuration is recorded and
    /// surfaced at [`Self::try_build`] as the same named [`ConfigError`] the
    /// detector constructor returns; the builder keeps its chain style, like
    /// the existing detector-adding methods.
    pub fn cycle(
        mut self,
        min_repetitions: usize,
        max_period: usize,
        break_prompt: String,
        stop_after: Option<usize>,
    ) -> Self {
        match CycleDetector::new(min_repetitions, max_period, break_prompt, stop_after) {
            Ok(detector) => self.detectors.push(Box::new(detector)),
            Err(err) => {
                if self.pending_error.is_none() {
                    self.pending_error = Some(err);
                }
            }
        }
        self
    }

    /// Build the policy.
    ///
    /// # Errors
    ///
    /// The recorded [`CycleDetector`] configuration error from [`Self::cycle`]
    /// if one was recorded, else [`ConfigError::EmptyProviderName`] if the
    /// provider name is empty.
    pub fn try_build(self) -> Result<LoopPolicy, ConfigError> {
        if let Some(err) = self.pending_error {
            return Err(err);
        }
        if self.provider.is_empty() {
            return Err(ConfigError::EmptyProviderName);
        }
        Ok(LoopPolicy {
            provider: self.provider,
            detectors: self.detectors,
        })
    }
}

/// Per-provider selection of policies (omlx, nan, custom, …).
///
/// [`LoopPolicyRegistry::for_provider`] returns the configured policy for a
/// provider key, or the observe-only default for unknown keys — an
/// unconfigured provider never fires.
pub struct LoopPolicyRegistry {
    policies: BTreeMap<String, LoopPolicy>,
    default: LoopPolicy,
}

impl LoopPolicyRegistry {
    /// Start building a registry.
    pub fn builder() -> LoopPolicyRegistryBuilder {
        LoopPolicyRegistryBuilder {
            policies: BTreeMap::new(),
            duplicate: None,
        }
    }

    /// The policy for `provider`, or the observe-only default.
    pub fn for_provider(&self, provider: &str) -> &LoopPolicy {
        self.policies.get(provider).unwrap_or(&self.default)
    }

    /// The observe-only default policy used for unknown providers.
    pub fn default(&self) -> &LoopPolicy {
        &self.default
    }
}

/// Builder for [`LoopPolicyRegistry`]; rejects duplicate provider keys at
/// `try_build`.
pub struct LoopPolicyRegistryBuilder {
    policies: BTreeMap<String, LoopPolicy>,
    duplicate: Option<String>,
}

impl LoopPolicyRegistryBuilder {
    /// Register a policy under its provider key.
    pub fn add_policy(mut self, policy: LoopPolicy) -> Self {
        let name = policy.provider().to_string();
        if self.policies.contains_key(&name) {
            self.duplicate = Some(name.clone());
        }
        self.policies.insert(name, policy);
        self
    }

    /// Build the registry with an observe-only default.
    ///
    /// # Errors
    ///
    /// [`ConfigError::DuplicateProvider`] if two policies share a provider key.
    pub fn try_build(self) -> Result<LoopPolicyRegistry, ConfigError> {
        if let Some(provider) = self.duplicate {
            return Err(ConfigError::DuplicateProvider { provider });
        }
        Ok(LoopPolicyRegistry {
            policies: self.policies,
            default: LoopPolicy::observe_only("default"),
        })
    }
}
