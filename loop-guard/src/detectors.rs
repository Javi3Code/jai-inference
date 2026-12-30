//! The concrete detectors. Each is a standalone struct implementing
//! [`LoopDetector`] — composition, not inheritance. All of them are pure:
//! they read only the supplied signals and the caller-injected timestamps.

use crate::detector::LoopDetector;
use crate::error::ConfigError;
use crate::signal::Signal;
use crate::verdict::{Evidence, LoopAction, LoopVerdict};
use std::time::Duration;

/// Fires when the same tool signature repeats N consecutive times.
///
/// `None` signatures break the consecutive run (unknown ≠ a repeat), and a
/// current signal with an unknown signature never fires.
#[derive(Debug, Clone)]
pub struct RepeatSignatureDetector {
    threshold: usize,
    stop_after: Option<usize>,
    break_prompt: String,
}

impl RepeatSignatureDetector {
    /// Stable detector name.
    pub const NAME: &'static str = "repeat-signature";

    /// Build a detector.
    ///
    /// # Errors
    ///
    /// [`ConfigError::RepeatThresholdTooLow`] if `threshold < 2`,
    /// [`ConfigError::EmptyBreakPrompt`] if the prompt is empty,
    /// [`ConfigError::StopThresholdBelowThreshold`] if `stop_after` is below
    /// `threshold`.
    pub fn new(
        threshold: usize,
        break_prompt: String,
        stop_after: Option<usize>,
    ) -> Result<Self, ConfigError> {
        if threshold < 2 {
            return Err(ConfigError::RepeatThresholdTooLow { threshold });
        }
        if break_prompt.is_empty() {
            return Err(ConfigError::EmptyBreakPrompt);
        }
        if let Some(stop) = stop_after {
            if stop < threshold {
                return Err(ConfigError::StopThresholdBelowThreshold { stop, threshold });
            }
        }
        Ok(Self {
            threshold,
            stop_after,
            break_prompt,
        })
    }
}

impl LoopDetector for RepeatSignatureDetector {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn evaluate(&self, signal: &Signal, history: &[Signal]) -> LoopVerdict {
        let Some(sig) = signal.tool_signature_hash else {
            return LoopVerdict::observe();
        };
        let mut count = 1usize;
        for s in history.iter().rev() {
            if s.tool_signature_hash == Some(sig) {
                count += 1;
            } else {
                break;
            }
        }
        let evidence = vec![Evidence {
            metric: "consecutive_identical_signatures",
            observed: count as u64,
            threshold: self.threshold as u64,
        }];
        if let Some(stop) = self.stop_after {
            if count >= stop {
                return LoopVerdict {
                    action: LoopAction::Stop {
                        reason: format!(
                            "{count} identical tool signatures in a row (stop threshold {stop})"
                        ),
                    },
                    detector: Self::NAME,
                    evidence,
                };
            }
        }
        if count >= self.threshold {
            return LoopVerdict {
                action: LoopAction::Inject {
                    prompt: self.break_prompt.clone(),
                },
                detector: Self::NAME,
                evidence,
            };
        }
        LoopVerdict::observe()
    }
}

/// Fires when input tokens accumulate past a threshold within a window
/// without a new tool signature.
///
/// Only signals inside the window (relative to the current signal's injected
/// timestamp) and since the last different signature count. Signals with
/// unknown `tokens_in` contribute nothing — missing tokens are never treated
/// as zero burn that fires, nor as zero burn that blocks.
#[derive(Debug, Clone)]
pub struct BurnRateDetector {
    window: Duration,
    max_tokens_in: u64,
    stop_after: Option<u64>,
    break_prompt: String,
}

impl BurnRateDetector {
    /// Stable detector name.
    pub const NAME: &'static str = "burn-rate";

    /// Build a detector.
    ///
    /// # Errors
    ///
    /// [`ConfigError::ZeroWindow`] if `window` is zero,
    /// [`ConfigError::ZeroTokenThreshold`] if `max_tokens_in` is zero,
    /// [`ConfigError::EmptyBreakPrompt`] if the prompt is empty,
    /// [`ConfigError::StopThresholdBelowThreshold`] if `stop_after` is below
    /// `max_tokens_in`.
    pub fn new(
        window: Duration,
        max_tokens_in: u64,
        break_prompt: String,
        stop_after: Option<u64>,
    ) -> Result<Self, ConfigError> {
        if window.is_zero() {
            return Err(ConfigError::ZeroWindow);
        }
        if max_tokens_in == 0 {
            return Err(ConfigError::ZeroTokenThreshold);
        }
        if break_prompt.is_empty() {
            return Err(ConfigError::EmptyBreakPrompt);
        }
        if let Some(stop) = stop_after {
            if stop < max_tokens_in {
                return Err(ConfigError::StopThresholdBelowThreshold {
                    stop: stop as usize,
                    threshold: max_tokens_in as usize,
                });
            }
        }
        Ok(Self {
            window,
            max_tokens_in,
            stop_after,
            break_prompt,
        })
    }
}

impl LoopDetector for BurnRateDetector {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn evaluate(&self, signal: &Signal, history: &[Signal]) -> LoopVerdict {
        let Some(sig) = signal.tool_signature_hash else {
            return LoopVerdict::observe();
        };
        let mut sum = 0u64;
        if let Some(tokens) = signal.tokens_in {
            sum = sum.saturating_add(tokens);
        }
        for s in history.iter().rev() {
            if signal.timestamp.saturating_sub(s.timestamp) > self.window {
                break;
            }
            if s.tool_signature_hash != Some(sig) {
                // A different (or unknown) signature is progress: reset.
                break;
            }
            if let Some(tokens) = s.tokens_in {
                sum = sum.saturating_add(tokens);
            }
        }
        let evidence = vec![Evidence {
            metric: "tokens_in_in_window_without_new_signature",
            observed: sum,
            threshold: self.max_tokens_in,
        }];
        if let Some(stop) = self.stop_after {
            if sum >= stop {
                return LoopVerdict {
                    action: LoopAction::Stop {
                        reason: format!(
                            "{sum} input tokens burned in window without a new signature (stop threshold {stop})"
                        ),
                    },
                    detector: Self::NAME,
                    evidence,
                };
            }
        }
        if sum >= self.max_tokens_in {
            return LoopVerdict {
                action: LoopAction::Inject {
                    prompt: self.break_prompt.clone(),
                },
                detector: Self::NAME,
                evidence,
            };
        }
        LoopVerdict::observe()
    }
}

/// Fires when turn/tool counts grow past a limit while the tool signature
/// stays unchanged.
///
/// The measured span runs from the first signal of the current signature run
/// (the last signature change) to the current signal. A signature change
/// resets the spans; without history there is no baseline, so the detector
/// stays observe.
#[derive(Debug, Clone)]
pub struct NoProgressDetector {
    max_turn_span: u64,
    max_tool_span: u64,
    stop_after: Option<u64>,
    break_prompt: String,
}

impl NoProgressDetector {
    /// Stable detector name.
    pub const NAME: &'static str = "no-progress";

    /// Build a detector.
    ///
    /// # Errors
    ///
    /// [`ConfigError::ZeroSpan`] if either span limit is zero,
    /// [`ConfigError::EmptyBreakPrompt`] if the prompt is empty,
    /// [`ConfigError::StopThresholdBelowSpan`] if `stop_after` is below
    /// either span limit.
    pub fn new(
        max_turn_span: u64,
        max_tool_span: u64,
        break_prompt: String,
        stop_after: Option<u64>,
    ) -> Result<Self, ConfigError> {
        if max_turn_span == 0 || max_tool_span == 0 {
            return Err(ConfigError::ZeroSpan);
        }
        if break_prompt.is_empty() {
            return Err(ConfigError::EmptyBreakPrompt);
        }
        if let Some(stop) = stop_after {
            let largest = max_turn_span.max(max_tool_span);
            if stop < largest {
                return Err(ConfigError::StopThresholdBelowSpan {
                    stop,
                    span: largest,
                });
            }
        }
        Ok(Self {
            max_turn_span,
            max_tool_span,
            stop_after,
            break_prompt,
        })
    }
}

impl LoopDetector for NoProgressDetector {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn evaluate(&self, signal: &Signal, history: &[Signal]) -> LoopVerdict {
        let Some(sig) = signal.tool_signature_hash else {
            return LoopVerdict::observe();
        };
        if history.is_empty() {
            return LoopVerdict::observe();
        }
        // Find the first signal of the current signature run: walk back to
        // the last signal with a different (or unknown) signature.
        let mut run_start = 0usize;
        let mut i = history.len();
        while i > 0 {
            i -= 1;
            if history[i].tool_signature_hash != Some(sig) {
                run_start = i + 1;
                break;
            }
        }
        if run_start >= history.len() {
            // The current signature has no earlier occurrence: no baseline.
            return LoopVerdict::observe();
        }
        let base = &history[run_start];
        let turn_span = signal.turn_index.saturating_sub(base.turn_index);
        let tool_span = signal.tool_count.saturating_sub(base.tool_count);
        if turn_span < self.max_turn_span && tool_span < self.max_tool_span {
            return LoopVerdict::observe();
        }
        let evidence = vec![
            Evidence {
                metric: "turn_span_without_signature_change",
                observed: turn_span,
                threshold: self.max_turn_span,
            },
            Evidence {
                metric: "tool_span_without_signature_change",
                observed: tool_span,
                threshold: self.max_tool_span,
            },
        ];
        let observed = turn_span.max(tool_span);
        if let Some(stop) = self.stop_after {
            if observed >= stop {
                return LoopVerdict {
                    action: LoopAction::Stop {
                        reason: format!(
                            "no signature change across {turn_span} turns / {tool_span} tool calls (stop threshold {stop})"
                        ),
                    },
                    detector: Self::NAME,
                    evidence,
                };
            }
        }
        LoopVerdict {
            action: LoopAction::Inject {
                prompt: self.break_prompt.clone(),
            },
            detector: Self::NAME,
            evidence,
        }
    }
}

/// Fires when a block of tool signatures repeats at the end of the signal
/// sequence — the A-B-A-B pattern and longer cycles.
///
/// The inspected sequence is the caller-supplied `history` (oldest → newest)
/// followed by the current signal. For each candidate period `p` in
/// `2..=max_period` the detector counts the trailing consecutive blocks of
/// length `p` that are element-wise identical, ending at the current signal;
/// every signature in the inspected window must be `Some(_)` — an unknown
/// never counts as a confirmed repeat — and the period-p block must hold at
/// least two distinct signature values (an all-identical block is
/// [`RepeatSignatureDetector`]'s job and never fires `cycle`). The valid
/// period with the most repetitions wins (ties → smallest period) and fires
/// when repetitions reach `min_repetitions`: `Stop { reason }` when
/// `stop_after` is set and the repetitions reach it, otherwise `Inject`.
/// Evaluation allocates nothing beyond the verdict and reads no clock.
#[derive(Debug, Clone)]
pub struct CycleDetector {
    min_repetitions: usize,
    max_period: usize,
    stop_after: Option<usize>,
    break_prompt: String,
}

impl CycleDetector {
    /// Stable detector name.
    pub const NAME: &'static str = "cycle";

    /// The upper bound on `max_period` (advisory R2-001/R4-2, ODD
    /// loop-guard-adapter T5): the invariants the crate itself enforces
    /// are that the evaluated period range stays bounded and the
    /// per-evaluation work stays finite; [`Self::min_history`] is
    /// saturating, so it can never overflow for any `min_repetitions`.
    /// Fitting `min_history` inside a consumer's retained history is the
    /// consumer's own check — the crate fixes no history size (both
    /// proxies retain 64 entries and refuse at startup a cycle config
    /// whose prerequisite cannot fit). A larger value is refused with
    /// [`ConfigError::CycleMaxPeriodTooHigh`].
    pub const MAX_PERIOD: usize = 32;

    /// Build a detector.
    ///
    /// # Errors
    ///
    /// [`ConfigError::CycleMinRepetitionsTooLow`] if `min_repetitions < 2`,
    /// [`ConfigError::CycleMaxPeriodTooLow`] if `max_period < 2`,
    /// [`ConfigError::CycleMaxPeriodTooHigh`] if `max_period >
    /// Self::MAX_PERIOD`,
    /// [`ConfigError::EmptyBreakPrompt`] if the prompt is empty,
    /// [`ConfigError::StopThresholdBelowCycle`] if `stop_after` is below
    /// `min_repetitions`.
    pub fn new(
        min_repetitions: usize,
        max_period: usize,
        break_prompt: String,
        stop_after: Option<usize>,
    ) -> Result<Self, ConfigError> {
        if min_repetitions < 2 {
            return Err(ConfigError::CycleMinRepetitionsTooLow { min_repetitions });
        }
        if max_period < 2 {
            return Err(ConfigError::CycleMaxPeriodTooLow { max_period });
        }
        if max_period > Self::MAX_PERIOD {
            return Err(ConfigError::CycleMaxPeriodTooHigh { max_period });
        }
        if break_prompt.is_empty() {
            return Err(ConfigError::EmptyBreakPrompt);
        }
        if let Some(stop) = stop_after {
            if stop < min_repetitions {
                return Err(ConfigError::StopThresholdBelowCycle {
                    stop,
                    threshold: min_repetitions,
                });
            }
        }
        Ok(Self {
            min_repetitions,
            max_period,
            stop_after,
            break_prompt,
        })
    }
}

impl LoopDetector for CycleDetector {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn min_history(&self) -> usize {
        // The worst-case period needs max_period entries per repetition; the
        // current signal is the one entry beyond the history. The
        // saturating arithmetic keeps the prerequisite finite for any
        // min_repetitions (advisory R2-001): an out-of-reach prerequisite
        // simply gates the detector out instead of overflowing (a debug
        // panic or a release wrap). max_period is validated <= MAX_PERIOD
        // and min_repetitions >= 2, so the product is >= 4 and the
        // subtraction never underflows.
        self.max_period
            .saturating_mul(self.min_repetitions)
            .saturating_sub(1)
    }

    fn evaluate(&self, signal: &Signal, history: &[Signal]) -> LoopVerdict {
        // The sequence is history (oldest → newest) + current signal, as a
        // view — no allocation. Index history.len() is the current signal.
        let seq_len = history.len() + 1;
        let seq = |i: usize| -> Option<u64> {
            if i < history.len() {
                history[i].tool_signature_hash
            } else {
                signal.tool_signature_hash
            }
        };

        let mut best: Option<(usize, usize)> = None; // (repetitions, period)

        for period in 2..=self.max_period {
            // A repeat needs at least two period-p blocks in the sequence.
            // The division form keeps the comparison overflow-safe for any
            // seq_len (advisory R2-001): `seq_len < 2 * period` can never
            // wrap. The loop itself is bounded by the validated max_period
            // (<= MAX_PERIOD).
            if period > seq_len / 2 {
                continue;
            }
            // Count the trailing consecutive blocks of length `period` that
            // are element-wise identical, walking back from the current
            // signal. A None signature never matches (unknown != identical)
            // and stops the walk.
            let mut repetitions = 1usize;
            let mut start = seq_len - period; // start of the trailing block
            while start >= period {
                let mut identical = true;
                for j in 0..period {
                    match (seq(start - period + j), seq(start + j)) {
                        (Some(a), Some(b)) if a == b => {}
                        _ => {
                            identical = false;
                            break;
                        }
                    }
                }
                if !identical {
                    break;
                }
                repetitions += 1;
                start -= period;
            }
            // Every signature in the inspected window (the trailing run of
            // blocks) must be Some: a None anywhere disqualifies the period
            // (unknown is never a confirmed repeat).
            if (start..seq_len).any(|i| seq(i).is_none()) {
                continue;
            }
            // The period-p block must hold at least two distinct signature
            // values: an all-identical block is repeat-signature's job. Every
            // block in the run is element-wise identical to the last, so
            // inspecting the last block decides it.
            let first = seq(seq_len - period);
            let mut distinct = false;
            for i in (seq_len - period + 1)..seq_len {
                if seq(i) != first {
                    distinct = true;
                    break;
                }
            }
            if !distinct {
                continue;
            }
            // The period with the most repetitions wins; ties keep the
            // smallest period (iteration is ascending, replacement strict).
            match best {
                None => best = Some((repetitions, period)),
                Some((best_reps, _)) if repetitions > best_reps => {
                    best = Some((repetitions, period));
                }
                Some(_) => {}
            }
        }

        let Some((repetitions, period)) = best else {
            return LoopVerdict::observe();
        };
        if repetitions < self.min_repetitions {
            return LoopVerdict::observe();
        }
        let evidence = vec![Evidence {
            metric: "cycle_repetitions",
            observed: repetitions as u64,
            threshold: self.min_repetitions as u64,
        }];
        if let Some(stop) = self.stop_after {
            if repetitions >= stop {
                return LoopVerdict {
                    action: LoopAction::Stop {
                        reason: format!(
                            "{repetitions} repetitions of a {period}-step tool-signature cycle (stop threshold {stop})"
                        ),
                    },
                    detector: Self::NAME,
                    evidence,
                };
            }
        }
        LoopVerdict {
            action: LoopAction::Inject {
                prompt: self.break_prompt.clone(),
            },
            detector: Self::NAME,
            evidence,
        }
    }
}
