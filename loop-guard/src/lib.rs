//! # loop-guard
//!
//! Dedicated, extensible loop detection for inference providers — a
//! composition-based sibling of the rate limiter, with **zero runtime
//! dependencies** (std only) and **no dependency on the rate-limiter core**.
//! It is not a service, binary or thread: adapters and proxies embed it and
//! decide what to do with the verdict it returns.
//!
//! The contract in one sentence: pure [`LoopDetector`]s consume caller-built
//! [`Signal`]s (unknown ≠ 0, timestamps injected by the caller) and return a
//! [`LoopVerdict`] carrying a [`LoopAction`] — `Observe`, `Inject { prompt }`
//! (break-prompt TEXT only; the crate never writes into a conversation), or
//! `Stop { reason }`. A [`LoopPolicy`] composes detectors in order and
//! returns the first non-Observe verdict; a [`LoopPolicyRegistry`] selects
//! the policy per provider key (omlx, nan, custom, …) and falls back to an
//! observe-only default, so **nothing fires until configured**.
//!
//! ```
//! use loop_guard::{LoopAction, LoopPolicy, RepeatSignatureDetector, Signal};
//! use std::time::Duration;
//!
//! // A policy for "omlx" with a repeat-signature detector (3 identical calls).
//! let policy = LoopPolicy::builder("omlx")
//!     .add_detector(
//!         RepeatSignatureDetector::new(3, "You are repeating the same tool call. Change approach.".into(), None)
//!             .unwrap(),
//!     )
//!     .try_build()
//!     .unwrap();
//!
//! // Caller-injected timestamps; the detector never reads a clock.
//! let sig = |turn: u64| {
//!     let mut s = Signal::new(turn, turn, Duration::from_secs(turn * 10));
//!     s.tool_signature_hash = Some(0xDEAD);
//!     s
//! };
//! let history = vec![sig(1), sig(2)];
//!
//! match policy.evaluate(&sig(3), &history).action {
//!     LoopAction::Inject { prompt } => println!("inject: {prompt}"),
//!     LoopAction::Stop { reason } => println!("stop: {reason}"),
//!     LoopAction::Observe => {}
//! }
//! ```
//!
//! # Detectors
//!
//! - [`RepeatSignatureDetector`] — N consecutive identical
//!   `tool_signature_hash` values; `None` signatures break the run.
//! - [`BurnRateDetector`] — `tokens_in` accumulated over a window without a
//!   new signature; missing token counts never count as burn.
//! - [`NoProgressDetector`] — turn/tool counts grow past a limit while the
//!   signature stays unchanged; a signature change resets the spans.
//! - [`CycleDetector`] — a block of signatures repeating at the end of the
//!   sequence (A-B-A-B and longer cycles); the block must hold at least two
//!   distinct signature values and every signature in the inspected window
//!   must be `Some`.
//!
//! # Composition
//!
//! [`LoopPolicy`] holds `Box<dyn LoopDetector>`s (the trait is object-safe —
//! no inheritance chains), evaluates them in order, and stops at the first
//! non-Observe verdict. Invalid thresholds are rejected at construction with
//! a named [`ConfigError`].
//!
//! # Prerequisite-gated evaluation
//!
//! [`LoopDetector::min_history`] states how many history entries a detector
//! needs before it can evaluate meaningfully (default `0`; [`CycleDetector`]
//! requires `max_period * min_repetitions - 1`). A [`LoopPolicy`] skips a
//! detector whose prerequisite exceeds the history length — the detector is
//! not called. This is the whole staging: no expensive (semantic/embedding/
//! text) stage exists in this repository — there is no embedding
//! infrastructure to reuse, and the guard observes request metadata only —
//! so no further stage is built.

mod detector;
mod detectors;
mod error;
mod policy;
mod signal;
mod verdict;

pub use detector::LoopDetector;
pub use detectors::{BurnRateDetector, CycleDetector, NoProgressDetector, RepeatSignatureDetector};
pub use error::ConfigError;
pub use policy::{LoopPolicy, LoopPolicyBuilder, LoopPolicyRegistry, LoopPolicyRegistryBuilder};
pub use signal::Signal;
pub use verdict::{Evidence, LoopAction, LoopVerdict};
